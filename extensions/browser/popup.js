import {
  applyBatchSelectionAction,
  filterBatchItems,
  getBatchSelectionCounts,
  getUploadableBatchItems,
} from "./lib/batch-save.js";
import {
  formatAccessCodeToggleLabel,
  formatConnectionStatus,
  getMessagesForLanguage,
  localizeErrorResponse,
  localizeServerUrlError,
  t,
} from "./lib/i18n.js";
import { normalizeScannedMedia, scanDocumentMedia } from "./lib/page-scanner.js";
import {
  bindRadioGroup,
  bindToggleGroup,
  createViewFocusManager,
  syncDocumentLanguage,
} from "./lib/popup-a11y.js";
import {
  ACTION_TO_COMMAND_NAME,
  BROWSER_COMMAND_ONLY_ACTIONS,
  DEFAULT_SERVER_URL,
  DEFAULT_SETTINGS,
  DEFAULT_SHORTCUTS,
  SHORTCUT_ACTIONS,
  clampScrollDelay,
  eventToShortcut,
  filterFoldersForPicker,
  isLocalCorsServerUrl,
  normalizeServerUrl,
  resolveSelectedFolderId,
  serverOriginMatchPattern,
} from "./lib/suzaku-core.js";
import {
  ext,
  ensureContentScriptInjected,
  getActiveTab,
  getShortcutCapabilities,
  loadSettings,
  requestOriginPermission,
  saveSettings,
  sendRuntimeMessage,
} from "./lib/webext.js";

const views = {
  main: document.getElementById("view-main"),
  batch: document.getElementById("view-batch"),
  prefs: document.getElementById("view-prefs"),
};

const els = {
  // Main view
  statusPill: document.getElementById("status-pill"),
  statusText: document.getElementById("status-text"),
  offlineBanner: document.getElementById("offline-banner"),
  offlineBannerText: document.getElementById("offline-banner-text"),
  offlineRetryBtn: document.getElementById("offline-retry-btn"),
  actSaveUrl: document.getElementById("act-save-url"),
  actBatchSave: document.getElementById("act-batch-save"),
  actCaptureArea: document.getElementById("act-capture-area"),
  actCaptureVisible: document.getElementById("act-capture-visible"),
  actCapturePage: document.getElementById("act-capture-page"),
  inlineDragMode: document.getElementById("inline-drag-mode"),
  openPrefsBtn: document.getElementById("open-prefs-btn"),
  mainFeedback: document.getElementById("main-feedback"),

  // Batch view
  batchBackBtn: document.getElementById("batch-back-btn"),
  batchRescanBtn: document.getElementById("batch-rescan-btn"),
  batchSizeFilter: document.getElementById("batch-size-filter"),
  batchFolderFilter: document.getElementById("batch-folder-filter"),
  batchFolderSelect: document.getElementById("batch-folder-select"),
  batchNewFolderBtn: document.getElementById("batch-new-folder-btn"),
  batchNewFolderRow: document.getElementById("batch-new-folder-row"),
  batchNewFolderInput: document.getElementById("batch-new-folder-input"),
  batchNewFolderSave: document.getElementById("batch-new-folder-save"),
  batchTagsInput: document.getElementById("batch-tags-input"),
  batchBlobNote: document.getElementById("batch-blob-note"),
  batchFeedback: document.getElementById("batch-feedback"),
  batchGrid: document.getElementById("batch-grid"),
  batchSummary: document.getElementById("batch-summary"),
  batchCancelBtn: document.getElementById("batch-cancel-btn"),
  batchSubmitBtn: document.getElementById("batch-submit-btn"),
  selectAllBtn: document.getElementById("select-all-btn"),
  selectNoneBtn: document.getElementById("select-none-btn"),
  countAll: document.getElementById("count-all"),
  countImage: document.getElementById("count-image"),
  countVideo: document.getElementById("count-video"),
  filterChips: Array.from(document.querySelectorAll(".chip[data-filter]")),

  // Prefs view
  prefsBackBtn: document.getElementById("prefs-back-btn"),
  themeCards: Array.from(document.querySelectorAll("[data-theme-choice]")),
  dragCards: Array.from(document.querySelectorAll("[data-drag-choice]")),
  formatBtns: Array.from(document.querySelectorAll("[data-format-choice]")),
  connModeBtns: Array.from(document.querySelectorAll("[data-conn-mode]")),
  prefLanguage: document.getElementById("pref-language"),
  prefAltRightClick: document.getElementById("pref-alt-right-click"),
  prefAskWhere: document.getElementById("pref-ask-where"),
  prefDownloadBrowser: document.getElementById("pref-download-browser"),
  prefRetina: document.getElementById("pref-retina"),
  prefScrollDelay: document.getElementById("pref-scroll-delay"),
  connLocalBox: document.getElementById("conn-local-box"),
  connLocalStatus: document.getElementById("conn-local-status"),
  connLocalReconnect: document.getElementById("conn-local-reconnect"),
  connRemoteForm: document.getElementById("conn-remote-form"),
  prefServerUrl: document.getElementById("pref-server-url"),
  prefAccessCode: document.getElementById("pref-access-code"),
  toggleTokenBtn: document.getElementById("toggle-token-btn"),
  saveRemoteBtn: document.getElementById("save-remote-btn"),
  prefsConnFeedback: document.getElementById("prefs-conn-feedback"),
  prefFolderFilter: document.getElementById("pref-folder-filter"),
  prefFolderSelect: document.getElementById("pref-folder-select"),
  prefNewFolderBtn: document.getElementById("pref-new-folder-btn"),
  prefNewFolderRow: document.getElementById("pref-new-folder-row"),
  prefNewFolderInput: document.getElementById("pref-new-folder-input"),
  prefNewFolderSave: document.getElementById("pref-new-folder-save"),
  refreshFoldersBtn: document.getElementById("refresh-folders-btn"),
  prefDefaultTags: document.getElementById("pref-default-tags"),
  shortcutsList: document.getElementById("shortcuts-list"),
  prefsShortcutsFeedback: document.getElementById("prefs-shortcuts-feedback"),
  resetShortcutsBtn: document.getElementById("reset-shortcuts-btn"),
  openBrowserShortcutsBtn: document.getElementById("open-browser-shortcuts-btn"),
  downloadDebugBtn: document.getElementById("download-debug-btn"),
};

const state = {
  settings: { ...DEFAULT_SETTINGS },
  browserCommands: {},
  shortcutCapabilities: getShortcutCapabilities(),
  lang: "en",
  connected: false,
  connectionState: { kind: "checking", serverUrl: DEFAULT_SERVER_URL },
  accessCodeVisible: false,
  folders: [],
  batchTabId: null,
  batchPageUrl: "",
  batchItems: [],
  batchSkippedBlobVideos: 0,
  batchFilter: "all",
  batchMinEdge: 0,
  batchBusy: false,
  batchCancelling: false,
  activeBatchId: null,
  batchProgress: null,
  batchFolderQuery: "",
  prefFolderQuery: "",
  recordingShortcutAction: null,
};

const viewFocusManager = createViewFocusManager({
  views,
  entryTargets: {
    batch: els.batchBackBtn,
    prefs: els.prefsBackBtn,
  },
  defaultView: "main",
  fallbackFocusTarget: els.actSaveUrl,
  doc: document,
});

const themeRadioGroup = bindRadioGroup({
  buttons: els.themeCards,
  getValue: (card) => card.dataset.themeChoice,
  onSelect: (theme) => {
    applyTheme(theme);
    void updatePreference({ theme });
  },
});

const dragRadioGroup = bindRadioGroup({
  buttons: els.dragCards,
  getValue: (card) => card.dataset.dragChoice,
  onSelect: (dragMode) => {
    applyDragModeUI(dragMode);
    void updatePreference({ dragMode });
  },
});

const formatRadioGroup = bindRadioGroup({
  buttons: els.formatBtns,
  getValue: (btn) => btn.dataset.formatChoice,
  onSelect: (screenshotFormat) => {
    applyFormatUI(screenshotFormat);
    void updatePreference({ screenshotFormat });
  },
});

const connModeRadioGroup = bindRadioGroup({
  buttons: els.connModeBtns,
  getValue: (btn) => btn.dataset.connMode,
  onSelect: async (connectionMode) => {
    clearFeedback(els.prefsConnFeedback);
    applyConnectionModeUI(connectionMode);
    await updatePreference({ connectionMode });
    if (connectionMode === "local") {
      await refreshConnection();
    }
  },
});

const filterToggleGroup = bindToggleGroup({
  buttons: els.filterChips,
  getValue: (chip) => chip.dataset.filter || "all",
  onSelect: (filter) => {
    state.batchFilter = filter || "all";
    renderBatchGrid();
  },
});

const shortcutRows = new Map();
const activeFeedback = new Map();

function showView(name, options) {
  viewFocusManager.showView(name, options);
  document.body.classList.toggle("wide-view", name !== "main");
}

function showLocalizedFeedback(el, tone, key, vars) {
  activeFeedback.set(el, { tone, render: (lang) => t(lang, key, vars) });
  el.dataset.tone = tone;
  el.textContent = t(state.lang, key, vars);
  el.hidden = false;
}

function showDynamicFeedback(el, tone, render) {
  activeFeedback.set(el, { tone, render });
  el.dataset.tone = tone;
  el.textContent = render(state.lang);
  el.hidden = false;
}

function clearFeedback(el) {
  activeFeedback.delete(el);
  el.hidden = true;
  el.textContent = "";
}

function renderActiveFeedback() {
  for (const [el, entry] of activeFeedback) {
    if (!el.hidden) {
      el.dataset.tone = entry.tone;
      el.textContent = entry.render(state.lang);
    }
  }
}

function renderAccessCodeVisibility() {
  els.prefAccessCode.type = state.accessCodeVisible ? "text" : "password";
  els.toggleTokenBtn.textContent = formatAccessCodeToggleLabel(
    state.lang,
    state.accessCodeVisible,
  );
}

function renderConnectionStatus() {
  const view = formatConnectionStatus(state.lang, state.connectionState);
  setStatus(view.pillState, view.pillText);
  els.offlineBanner.hidden = !view.showBanner;
  if (view.showBanner) {
    els.offlineBannerText.textContent = view.bannerText;
  }
  if (view.localStatusText) {
    els.connLocalStatus.textContent = view.localStatusText;
  }
}

function renderBatchBlobNote() {
  if (state.batchSkippedBlobVideos > 0) {
    els.batchBlobNote.textContent = t(state.lang, "batch.skippedBlobVideos", {
      count: state.batchSkippedBlobVideos,
    });
    els.batchBlobNote.hidden = false;
  } else {
    els.batchBlobNote.hidden = true;
  }
}

function applyTheme(theme) {
  if (theme === "light" || theme === "dark") {
    document.documentElement.dataset.theme = theme;
  } else {
    delete document.documentElement.dataset.theme;
  }
  themeRadioGroup.sync(theme);
}

function applyLanguage(languagePref) {
  const { lang } = getMessagesForLanguage(languagePref);
  state.lang = lang;
  syncDocumentLanguage(document, lang);
  for (const node of document.querySelectorAll("[data-i18n]")) {
    const key = node.getAttribute("data-i18n");
    if (key) {
      node.textContent = t(lang, key);
    }
  }
  for (const node of document.querySelectorAll("[data-i18n-placeholder]")) {
    const key = node.getAttribute("data-i18n-placeholder");
    if (key) {
      node.setAttribute("placeholder", t(lang, key));
    }
  }
  for (const node of document.querySelectorAll("[data-i18n-title]")) {
    const key = node.getAttribute("data-i18n-title");
    if (key) {
      node.setAttribute("title", t(lang, key));
    }
  }
  for (const node of document.querySelectorAll("[data-i18n-aria-label]")) {
    const key = node.getAttribute("data-i18n-aria-label");
    if (key) {
      node.setAttribute("aria-label", t(lang, key));
    }
  }
  renderConnectionStatus();
  renderAccessCodeVisibility();
  renderActiveFeedback();
  syncFolderSelects(state.folders);
  renderBatchBlobNote();
  renderBatchGrid();
  renderShortcutsList();
}

function displayShortcutForAction(action) {
  const commandName = ACTION_TO_COMMAND_NAME[action];
  const browserShortcut = commandName ? state.browserCommands[commandName] : "";
  if (BROWSER_COMMAND_ONLY_ACTIONS.includes(action)) {
    return browserShortcut || t(state.lang, "prefs.shortcutNotSet");
  }
  const custom = state.settings.shortcuts?.[action];
  if (custom && custom !== DEFAULT_SHORTCUTS[action]) {
    return custom;
  }
  return browserShortcut || custom || DEFAULT_SHORTCUTS[action];
}

function updateShortcutBadges() {
  for (const action of SHORTCUT_ACTIONS) {
    const kbd = document.getElementById(`kbd-${action}`);
    if (kbd) {
      kbd.textContent = displayShortcutForAction(action);
    }
  }
}

function applyDragModeUI(mode) {
  els.inlineDragMode.value = mode;
  dragRadioGroup.sync(mode);
}

function applyFormatUI(format) {
  formatRadioGroup.sync(format);
}

function applyConnectionModeUI(mode) {
  connModeRadioGroup.sync(mode);
  els.connLocalBox.hidden = mode !== "local";
  els.connRemoteForm.hidden = mode !== "remote";
}

function populateFolderSelect(selectEl, folders, selectedId, query = "") {
  const { folders: filtered, totalMatches, truncated } = filterFoldersForPicker(
    folders,
    query,
    selectedId,
  );
  selectEl.replaceChildren();
  const rootOpt = document.createElement("option");
  rootOpt.value = "";
  rootOpt.textContent = t(state.lang, "batch.folderRoot");
  selectEl.appendChild(rootOpt);
  for (const folder of filtered) {
    const opt = document.createElement("option");
    opt.value = folder.id;
    opt.textContent = folder.label || folder.name;
    if (folder.isLocked) opt.disabled = true;
    selectEl.appendChild(opt);
  }
  if (truncated) {
    const hintOpt = document.createElement("option");
    hintOpt.value = "";
    hintOpt.disabled = true;
    hintOpt.textContent = t(state.lang, "folder.truncatedHint", {
      shown: filtered.length,
      total: totalMatches,
    });
    selectEl.appendChild(hintOpt);
  }
  selectEl.value = selectedId || "";
}

function syncFolderSelects(folders) {
  state.folders = Array.isArray(folders) ? folders : [];
  const { selectedFolderId, shouldClear } = resolveSelectedFolderId(
    state.folders,
    state.settings.folderId,
  );
  if (shouldClear) {
    state.settings.folderId = "";
    void saveSettings({ folderId: "" });
  }
  populateFolderSelect(
    els.prefFolderSelect,
    state.folders,
    selectedFolderId,
    state.prefFolderQuery,
  );
  const currentBatchFolder = els.batchFolderSelect.value || selectedFolderId;
  populateFolderSelect(
    els.batchFolderSelect,
    state.folders,
    currentBatchFolder,
    state.batchFolderQuery,
  );
}

function setStatus(kind, message) {
  els.statusPill.dataset.state = kind;
  els.statusText.textContent = message;
}

async function refreshConnection() {
  state.connected = false;
  state.connectionState = { kind: "checking", serverUrl: DEFAULT_SERVER_URL };
  renderConnectionStatus();

  const res = await sendRuntimeMessage({ type: "suzaku:check-connection" });
  if (res && res.ok) {
    state.connected = true;
    state.connectionState = {
      kind: "connected",
      mode: res.mode || state.settings.connectionMode,
      serverUrl: res.serverUrl || DEFAULT_SERVER_URL,
      libraryName: res.libraryInfo?.discoveryName || res.libraryInfo?.name || "",
      totalItems: res.libraryInfo?.totalItems,
    };
    renderConnectionStatus();
    syncFolderSelects(res.folders || []);
  } else {
    state.connected = false;
    state.connectionState = {
      kind: "error",
      mode: state.settings.connectionMode,
      code: res?.code || "ERROR",
      params: res?.params || null,
      hasToken: Boolean(state.settings.token.trim()),
    };
    renderConnectionStatus();
  }
}

async function updatePreference(patch) {
  state.settings = { ...state.settings, ...patch };
  await saveSettings(patch);
}

// ---------- Main Menu Actions ----------
async function handleSaveUrl() {
  clearFeedback(els.mainFeedback);
  els.actSaveUrl.disabled = true;
  try {
    const tab = await getActiveTab();
    if (!tab?.url) {
      showLocalizedFeedback(els.mainFeedback, "error", "feedback.noActiveTab");
      return;
    }
    const res = await sendRuntimeMessage({
      type: "suzaku:save-bookmark",
      payload: {
        url: tab.url,
        tabTitle: tab.title || "",
        windowId: tab.windowId,
        tabId: tab.id,
      },
    });
    if (res && res.ok) {
      if (res.data?.duplicate) {
        showLocalizedFeedback(els.mainFeedback, "warn", "feedback.bookmarkDuplicate");
      } else {
        showLocalizedFeedback(els.mainFeedback, "ok", "feedback.bookmarkSaved", {
          title: res.title || tab.title || tab.url,
        });
      }
    } else {
      showDynamicFeedback(els.mainFeedback, "error", (lang) =>
        localizeErrorResponse(lang, res, "feedback.bookmarkSaveFailed"),
      );
    }
  } catch {
    showLocalizedFeedback(els.mainFeedback, "error", "feedback.bookmarkSaveFailed");
  } finally {
    els.actSaveUrl.disabled = false;
  }
}

async function triggerTabCapture(action) {
  clearFeedback(els.mainFeedback);
  const tab = await getActiveTab();
  if (!tab || typeof tab.id !== "number") {
    showLocalizedFeedback(els.mainFeedback, "error", "feedback.noActiveTab");
    return;
  }
  if (!tab.url || (!tab.url.startsWith("http://") && !tab.url.startsWith("https://"))) {
    showLocalizedFeedback(els.mainFeedback, "warn", "feedback.screenshotHttpOnly");
    return;
  }
  const res = await sendRuntimeMessage({
    type: "suzaku:dispatch-action",
    action,
    tabId: tab.id,
  });
  if (res && res.ok) {
    window.close();
  } else {
    showDynamicFeedback(els.mainFeedback, "error", (lang) =>
      localizeErrorResponse(lang, res, "feedback.captureStartFailed"),
    );
  }
}

// ---------- Batch Save View ----------
function currentBatchFilter() {
  return { typeFilter: state.batchFilter, minEdge: state.batchMinEdge };
}

function visibleBatchItems() {
  return filterBatchItems(state.batchItems, currentBatchFilter());
}

function updateBatchCounters() {
  const counts = getBatchSelectionCounts(state.batchItems, currentBatchFilter());

  els.countAll.textContent = String(counts.total);
  els.countImage.textContent = String(counts.images);
  els.countVideo.textContent = String(counts.videos);
  els.batchSummary.textContent = counts.isFiltered
    ? t(state.lang, "batch.summaryFiltered", {
        selected: counts.visibleSelected,
        visible: counts.visible,
        total: counts.total,
      })
    : t(state.lang, "batch.summary", {
        selected: counts.visibleSelected,
        total: counts.total,
      });
  if (state.batchBusy) {
    if (state.batchCancelling) {
      els.batchSubmitBtn.textContent = t(state.lang, "batch.cancelling");
    } else if (state.batchProgress && state.batchProgress.total > 0) {
      els.batchSubmitBtn.textContent = t(state.lang, "batch.savingProgress", {
        uploaded: state.batchProgress.uploaded,
        total: state.batchProgress.total,
      });
    } else {
      els.batchSubmitBtn.textContent = t(state.lang, "batch.saving");
    }
  } else {
    els.batchSubmitBtn.textContent = t(state.lang, "batch.saveSelected", {
      count: counts.visibleSelected,
    });
  }
  els.batchSubmitBtn.disabled = state.batchBusy || counts.visibleSelected === 0;
  els.batchCancelBtn.hidden = !state.batchBusy;
  els.batchCancelBtn.disabled = !state.batchBusy || state.batchCancelling;
  els.batchCancelBtn.textContent = state.batchCancelling
    ? t(state.lang, "batch.cancelling")
    : t(state.lang, "modal.cancel");
}

function renderBatchGrid() {
  els.batchGrid.replaceChildren();
  const visible = visibleBatchItems();
  if (visible.length === 0 && state.batchItems.length > 0) {
    const empty = document.createElement("div");
    empty.className = "batch-empty-state";
    empty.textContent = t(state.lang, "batch.emptyFiltered");
    els.batchGrid.appendChild(empty);
    updateBatchCounters();
    return;
  }
  for (const item of visible) {
    const card = document.createElement("label");
    card.className = `media-card${item.selected ? " selected" : ""}`;
    card.title = item.resultError ? `${item.name} — ${item.resultError}` : `${item.name}\n${item.url}`;

    const thumbWrap = document.createElement("div");
    thumbWrap.className = "media-thumb-wrap";

    if (item.kind === "image" || item.poster) {
      const img = document.createElement("img");
      img.className = "media-thumb";
      img.loading = "lazy";
      img.referrerPolicy = "no-referrer";
      img.src = item.kind === "image" ? item.url : item.poster;
      img.alt = item.name;
      thumbWrap.appendChild(img);
    } else {
      const ph = document.createElement("span");
      ph.className = "media-video-placeholder";
      ph.textContent = t(state.lang, "batch.videoLabel");
      thumbWrap.appendChild(ph);
    }

    const cb = document.createElement("input");
    cb.type = "checkbox";
    cb.className = "media-checkbox";
    cb.checked = item.selected;
    cb.disabled = state.batchBusy;
    cb.addEventListener("change", () => {
      item.selected = cb.checked;
      card.classList.toggle("selected", item.selected);
      updateBatchCounters();
    });
    thumbWrap.appendChild(cb);

    const badge = document.createElement("span");
    badge.className = "media-kind-badge";
    badge.textContent = item.kind === "video" ? "VID" : "IMG";
    thumbWrap.appendChild(badge);

    if (item.resultStatus) {
      const rb = document.createElement("span");
      rb.className = "media-result-badge";
      rb.dataset.status = item.resultStatus;
      rb.textContent =
        item.resultStatus === "success"
          ? t(state.lang, "batch.resultSaved")
          : item.resultStatus === "duplicate"
            ? t(state.lang, "batch.resultDuplicate")
            : item.resultError || t(state.lang, "batch.resultError");
      thumbWrap.appendChild(rb);
    }

    const meta = document.createElement("div");
    meta.className = "media-meta";
    const nameEl = document.createElement("span");
    nameEl.className = "media-name";
    nameEl.textContent = item.name;
    const dimsEl = document.createElement("span");
    dimsEl.className = "media-dims";
    dimsEl.textContent =
      item.width > 0 && item.height > 0
        ? `${item.width}×${item.height}`
        : t(state.lang, item.kind === "video" ? "batch.kindVideo" : "batch.kindImage");
    meta.append(nameEl, dimsEl);

    card.append(thumbWrap, meta);
    els.batchGrid.appendChild(card);
  }
  updateBatchCounters();
}

async function openBatchView(opener = null) {
  clearFeedback(els.mainFeedback);
  clearFeedback(els.batchFeedback);
  els.batchTagsInput.value = state.settings.defaultTags || "";
  state.batchFolderQuery = "";
  els.batchFolderFilter.value = "";
  populateFolderSelect(els.batchFolderSelect, state.folders, state.settings.folderId, "");
  showView("batch", { opener });
  await scanActiveTabForBatch();
}

async function scanActiveTabForBatch() {
  clearFeedback(els.batchFeedback);
  try {
    const tab = await getActiveTab();
    if (!tab || typeof tab.id !== "number") {
      showLocalizedFeedback(els.batchFeedback, "error", "batch.errNoActiveTab");
      return;
    }
    if (!tab.url || (!tab.url.startsWith("http://") && !tab.url.startsWith("https://"))) {
      showLocalizedFeedback(els.batchFeedback, "error", "batch.errHttpOnly");
      return;
    }
    const executions = await ext.scripting.executeScript({
      target: { tabId: tab.id },
      func: scanDocumentMedia,
    });
    const scanResult = executions?.[0]?.result;
    const baseUrl = scanResult?.baseUrl || scanResult?.pageUrl || tab.url;
    const normalized = normalizeScannedMedia(scanResult?.items ?? [], baseUrl);

    state.batchTabId = tab.id;
    state.batchPageUrl = scanResult?.pageUrl || tab.url;
    state.batchFilter = "all";
    state.batchMinEdge = 0;
    els.batchSizeFilter.value = "0";
    filterToggleGroup.sync("all");

    state.batchItems = normalized.items.map((item) => ({
      ...item,
      selected: true,
      resultStatus: null,
      resultError: null,
    }));

    state.batchSkippedBlobVideos = normalized.skippedBlobVideos;
    renderBatchBlobNote();

    if (state.batchItems.length === 0) {
      showLocalizedFeedback(els.batchFeedback, "warn", "batch.emptyPage");
    }
    renderBatchGrid();
  } catch {
    showLocalizedFeedback(els.batchFeedback, "error", "batch.errScanFailed");
  }
}

async function handleBatchSubmit() {
  clearFeedback(els.batchFeedback);
  const chosen = getUploadableBatchItems(state.batchItems, currentBatchFilter());
  if (chosen.length === 0) return;

  const batchId = `popup-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
  state.batchBusy = true;
  state.batchCancelling = false;
  state.activeBatchId = batchId;
  state.batchProgress = { fetched: 0, uploaded: 0, total: chosen.length };
  for (const item of chosen) {
    item.resultStatus = null;
    item.resultError = null;
  }
  renderBatchGrid();

  try {
    const res = await sendRuntimeMessage({
      type: "suzaku:batch-save",
      tabId: state.batchTabId,
      payload: {
        batchId,
        items: chosen,
        folderId: els.batchFolderSelect.value || undefined,
        tags: els.batchTagsInput.value,
        pageUrl: state.batchPageUrl,
      },
    });
    if (!res || !res.ok) {
      if (res?.code === "ABORTED") {
        const partial = res.outcome;
        if (partial && Array.isArray(partial.results)) {
          for (const entry of partial.results) {
            if (!entry) continue;
            const target = chosen[entry.index];
            if (!target) continue;
            if (entry.status === "success") {
              target.resultStatus = entry.data?.duplicate ? "duplicate" : "success";
              target.resultError = null;
              target.selected = false;
            } else if (entry.status === "error") {
              target.resultStatus = "error";
              target.resultError = entry.error || t(state.lang, "batch.resultError");
            }
          }
        }
        const savedCount = partial?.succeeded ?? res.params?.succeeded ?? 0;
        const failedCount = partial?.failed ?? res.params?.failed ?? 0;
        const totalCount = partial?.total ?? res.params?.total ?? chosen.length;
        if (failedCount > 0) {
          showLocalizedFeedback(els.batchFeedback, "warn", "batch.statusCancelledPartial", {
            succeeded: savedCount,
            failed: failedCount,
            total: totalCount,
          });
        } else if (savedCount > 0) {
          showLocalizedFeedback(els.batchFeedback, "warn", "batch.statusCancelledSaved", {
            succeeded: savedCount,
            total: totalCount,
          });
        } else {
          showLocalizedFeedback(els.batchFeedback, "warn", "batch.statusCancelled");
        }
      } else {
        showDynamicFeedback(els.batchFeedback, "error", (lang) =>
          localizeErrorResponse(lang, res, "batch.errSaveFailed"),
        );
      }
      return;
    }
    const outcome = res.outcome;
    for (const entry of outcome.results) {
      const target = chosen[entry.index];
      if (!target) continue;
      if (entry.status === "success") {
        target.resultStatus = entry.data?.duplicate ? "duplicate" : "success";
        target.resultError = null;
        target.selected = false;
      } else {
        target.resultStatus = "error";
        target.resultError = entry.error || t(state.lang, "batch.resultError");
      }
    }
    const tone = outcome.failed === 0 ? "ok" : outcome.succeeded > 0 ? "warn" : "error";
    if (outcome.failed) {
      showLocalizedFeedback(els.batchFeedback, tone, "batch.statusSavedWithFailures", {
        succeeded: outcome.succeeded,
        total: outcome.total,
        failed: outcome.failed,
      });
    } else {
      showLocalizedFeedback(els.batchFeedback, tone, "batch.statusSaved", {
        succeeded: outcome.succeeded,
        total: outcome.total,
      });
    }
  } catch {
    showLocalizedFeedback(els.batchFeedback, "error", "batch.errSaveFailed");
  } finally {
    state.batchBusy = false;
    state.batchCancelling = false;
    state.activeBatchId = null;
    state.batchProgress = null;
    renderBatchGrid();
  }
}

async function handleBatchCancel() {
  if (!state.batchBusy || !state.activeBatchId || state.batchCancelling) return;
  state.batchCancelling = true;
  updateBatchCounters();
  try {
    await sendRuntimeMessage({
      type: "suzaku:cancel-batch-save",
      batchId: state.activeBatchId,
    });
  } catch {
    // Ignore cancel transport failures; main batch request will settle.
  }
}

async function createInlineFolder(inputEl, rowEl, selectEl, feedbackEl, parentId = "") {
  const folderName = inputEl.value.trim();
  if (!folderName) {
    showLocalizedFeedback(feedbackEl, "warn", "batch.errFolderNameRequired");
    inputEl.focus();
    return;
  }
  const res = await sendRuntimeMessage({
    type: "suzaku:create-folder",
    folderName,
    parent: parentId || undefined,
  });
  if (res && res.ok) {
    const createdId = String(res.folder.id);
    if (selectEl === els.prefFolderSelect) {
      state.prefFolderQuery = "";
      els.prefFolderFilter.value = "";
      state.settings.folderId = createdId;
      await updatePreference({ folderId: createdId });
    } else if (selectEl === els.batchFolderSelect) {
      state.batchFolderQuery = "";
      els.batchFolderFilter.value = "";
    }
    syncFolderSelects(res.folders || []);
    populateFolderSelect(selectEl, state.folders, createdId, "");
    selectEl.value = createdId;
    inputEl.value = "";
    rowEl.hidden = true;
    showLocalizedFeedback(feedbackEl, "ok", "batch.folderCreated", { name: res.folder.name });
  } else {
    showDynamicFeedback(feedbackEl, "error", (lang) =>
      localizeErrorResponse(lang, res, "batch.errCreateFolder"),
    );
  }
}

// ---------- Preferences: Connection & Shortcuts & Debug Report ----------
async function handleSaveRemote(event) {
  event.preventDefault();
  clearFeedback(els.prefsConnFeedback);

  let normalizedUrl;
  try {
    normalizedUrl = normalizeServerUrl(els.prefServerUrl.value);
  } catch (err) {
    showDynamicFeedback(els.prefsConnFeedback, "error", (lang) =>
      localizeServerUrlError(lang, err),
    );
    return;
  }

  const token = els.prefAccessCode.value.trim();
  if (!token) {
    showLocalizedFeedback(els.prefsConnFeedback, "warn", "prefs.accessCodeRequired");
    return;
  }

  if (!isLocalCorsServerUrl(normalizedUrl)) {
    const pattern = serverOriginMatchPattern(normalizedUrl);
    const granted = await requestOriginPermission(pattern);
    if (!granted) {
      showLocalizedFeedback(els.prefsConnFeedback, "warn", "prefs.permissionDenied", {
        origin: pattern,
      });
      return;
    }
  }

  els.prefServerUrl.value = normalizedUrl;
  await updatePreference({
    connectionMode: "remote",
    serverUrl: normalizedUrl,
    token,
  });

  els.saveRemoteBtn.disabled = true;
  try {
    await refreshConnection();
    if (state.connected) {
      showLocalizedFeedback(els.prefsConnFeedback, "ok", "prefs.remoteConnected");
    } else {
      const failedConnectionState = { ...state.connectionState };
      showDynamicFeedback(
        els.prefsConnFeedback,
        "error",
        (lang) =>
          formatConnectionStatus(lang, failedConnectionState).bannerText ||
          t(lang, "status.remoteOffline"),
      );
    }
  } finally {
    els.saveRemoteBtn.disabled = false;
  }
}

async function handleOpenBrowserShortcuts() {
  const caps = state.shortcutCapabilities || getShortcutCapabilities();
  if (caps.browser === "safari") {
    showLocalizedFeedback(els.prefsShortcutsFeedback, "warn", "prefs.shortcutsSafariGuide");
    return;
  }
  if (!caps.canOpenShortcutsPage) {
    showLocalizedFeedback(els.prefsShortcutsFeedback, "error", "prefs.shortcutsOpenFailed");
    return;
  }
  clearFeedback(els.prefsShortcutsFeedback);
  const res = await sendRuntimeMessage({ type: "suzaku:open-shortcuts" });
  if (!res || !res.ok) {
    showLocalizedFeedback(els.prefsShortcutsFeedback, "error", "prefs.shortcutsOpenFailed");
  }
}

const shortcutHint = document.createElement("p");
shortcutHint.className = "hint";

function ensureShortcutsListDom() {
  if (shortcutRows.size > 0) return;
  for (const action of SHORTCUT_ACTIONS) {
    const row = document.createElement("div");
    row.className = "shortcut-row";
    const label = document.createElement("span");
    label.className = "shortcut-name";
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "shortcut-btn";
    btn.dataset.shortcutAction = action;
    const isBrowserManaged = BROWSER_COMMAND_ONLY_ACTIONS.includes(action);
    btn.addEventListener("click", () => {
      clearFeedback(els.prefsShortcutsFeedback);
      if (isBrowserManaged && !state.shortcutCapabilities.canUpdateCommands) {
        state.recordingShortcutAction = null;
        renderShortcutsList();
        void handleOpenBrowserShortcuts();
        return;
      }
      state.recordingShortcutAction = state.recordingShortcutAction === action ? null : action;
      renderShortcutsList();
    });
    row.append(label, btn);
    els.shortcutsList.appendChild(row);
    shortcutRows.set(action, { label, btn, isBrowserManaged });
  }
  els.shortcutsList.appendChild(shortcutHint);
}

function renderShortcutsList() {
  ensureShortcutsListDom();
  const caps = state.shortcutCapabilities;
  const isSafari = caps.browser === "safari";
  for (const [action, { label, btn, isBrowserManaged }] of shortcutRows) {
    const editable = !isBrowserManaged || caps.canUpdateCommands;
    const recording = state.recordingShortcutAction === action;
    label.textContent = t(state.lang, `shortcut.${action}`);
    btn.classList.toggle("recording", recording);
    btn.textContent = recording ? t(state.lang, "prefs.shortcutPressKeys") : displayShortcutForAction(action);
    btn.setAttribute("aria-label", `${label.textContent} — ${btn.textContent}`);
    btn.title = t(state.lang, editable ? "prefs.shortcutEditInlineTitle"
      : isSafari ? "prefs.shortcutSafariTitle" : "prefs.shortcutOpenBrowserTitle");
    if (editable) btn.setAttribute("aria-pressed", String(recording));
    else btn.removeAttribute("aria-pressed");
  }
  shortcutHint.textContent = t(state.lang, caps.canUpdateCommands ? "prefs.shortcutsFirefoxHint"
    : isSafari ? "prefs.shortcutsSafariGuide" : "prefs.shortcutsBrowserHint");
  els.openBrowserShortcutsBtn.hidden = !caps.canOpenShortcutsPage;
  updateShortcutBadges();
}

document.addEventListener("keydown", async (event) => {
  if (!state.recordingShortcutAction) return;
  if (event.key === "Tab") {
    state.recordingShortcutAction = null;
    renderShortcutsList();
    return;
  }
  event.preventDefault();
  event.stopPropagation();
  if (event.key === "Escape") {
    state.recordingShortcutAction = null;
    renderShortcutsList();
    return;
  }
  const combo = eventToShortcut(event);
  if (!combo) return;
  const action = state.recordingShortcutAction;
  state.recordingShortcutAction = null;

  const isBrowserManaged = BROWSER_COMMAND_ONLY_ACTIONS.includes(action);
  if (isBrowserManaged && state.shortcutCapabilities?.canUpdateCommands) {
    const commandName = ACTION_TO_COMMAND_NAME[action];
    const res = await sendRuntimeMessage({
      type: "suzaku:update-command",
      name: commandName,
      shortcut: combo,
    });
    if (res && res.ok) {
      if (res.commands) {
        state.browserCommands = res.commands;
      }
      clearFeedback(els.prefsShortcutsFeedback);
    } else {
      if (res?.commands) {
        state.browserCommands = res.commands;
      }
      showLocalizedFeedback(els.prefsShortcutsFeedback, "error", "prefs.shortcutUpdateFailed");
    }
    renderShortcutsList();
    return;
  }

  const nextShortcuts = { ...(state.settings.shortcuts || DEFAULT_SHORTCUTS), [action]: combo };
  await updatePreference({ shortcuts: nextShortcuts });
  clearFeedback(els.prefsShortcutsFeedback);
  renderShortcutsList();
});

async function handleDownloadDebugReport() {
  const res = await sendRuntimeMessage({ type: "suzaku:get-debug-report" });
  if (!res || !res.ok || !res.report) {
    showLocalizedFeedback(els.prefsConnFeedback, "error", "prefs.debugReportFailed");
    return;
  }
  const stamp = new Date().toISOString().replace(/[:.]/g, "-");
  const filename = `suzaku-clipper-debug-${stamp}.json`;
  const blob = new Blob([JSON.stringify(res.report, null, 2)], { type: "application/json" });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

// ---------- Init ----------
async function init() {
  // On HTTP pages Chromium grants activeTab when the user opens the popup.
  // The content script guards against duplicate listeners on repeated opens.
  void getActiveTab().then((tab) => {
    if (tab?.url?.startsWith("http://") && typeof tab.id === "number") {
      return ensureContentScriptInjected(tab.id);
    }
  }).catch(() => {});
  const [loadedSettings, commandsRes] = await Promise.all([
    loadSettings(),
    sendRuntimeMessage({ type: "suzaku:get-commands" }),
  ]);
  state.settings = loadedSettings;
  state.browserCommands = commandsRes?.ok && commandsRes.commands ? commandsRes.commands : {};
  state.shortcutCapabilities = commandsRes?.capabilities || getShortcutCapabilities();

  applyTheme(state.settings.theme);
  applyLanguage(state.settings.language);
  applyDragModeUI(state.settings.dragMode);
  applyFormatUI(state.settings.screenshotFormat);
  applyConnectionModeUI(state.settings.connectionMode);
  filterToggleGroup.sync(state.batchFilter);

  els.prefLanguage.value = state.settings.language;
  els.prefAltRightClick.checked = state.settings.altRightClickSave;
  els.prefAskWhere.checked = state.settings.askWhereToSave;
  els.prefDownloadBrowser.checked = state.settings.downloadViaBrowser;
  els.prefRetina.checked = state.settings.retinaCapture;
  els.prefScrollDelay.value = String(state.settings.scrollDelaySec);
  els.prefServerUrl.value = state.settings.serverUrl;
  els.prefAccessCode.value = state.settings.token;
  els.prefDefaultTags.value = state.settings.defaultTags;

  // Main menu listeners
  els.statusPill.addEventListener("click", () => {
    if (state.connected) {
      void refreshConnection();
    } else {
      showView("prefs", { opener: els.statusPill });
    }
  });
  els.offlineRetryBtn.addEventListener("click", () => void refreshConnection());
  els.actSaveUrl.addEventListener("click", () => void handleSaveUrl());
  els.actBatchSave.addEventListener("click", () => void openBatchView(els.actBatchSave));
  els.actCaptureArea.addEventListener("click", () => void triggerTabCapture("captureArea"));
  els.actCaptureVisible.addEventListener("click", () => void triggerTabCapture("captureVisible"));
  els.actCapturePage.addEventListener("click", () => void triggerTabCapture("capturePage"));
  els.inlineDragMode.addEventListener("change", () => {
    const mode = els.inlineDragMode.value;
    applyDragModeUI(mode);
    void updatePreference({ dragMode: mode });
  });
  els.openPrefsBtn.addEventListener("click", () =>
    showView("prefs", { opener: els.openPrefsBtn }),
  );

  // Batch view listeners
  els.batchBackBtn.addEventListener("click", () => showView("main"));
  els.batchRescanBtn.addEventListener("click", () => void scanActiveTabForBatch());
  els.batchSizeFilter.addEventListener("change", () => {
    state.batchMinEdge = Number(els.batchSizeFilter.value) || 0;
    renderBatchGrid();
  });
  els.selectAllBtn.addEventListener("click", () => {
    applyBatchSelectionAction(state.batchItems, currentBatchFilter(), true);
    renderBatchGrid();
  });
  els.selectNoneBtn.addEventListener("click", () => {
    applyBatchSelectionAction(state.batchItems, currentBatchFilter(), false);
    renderBatchGrid();
  });
  els.batchSubmitBtn.addEventListener("click", () => void handleBatchSubmit());
  els.batchCancelBtn.addEventListener("click", () => void handleBatchCancel());
  els.batchFolderFilter.addEventListener("input", () => {
    state.batchFolderQuery = els.batchFolderFilter.value;
    populateFolderSelect(
      els.batchFolderSelect,
      state.folders,
      els.batchFolderSelect.value,
      state.batchFolderQuery,
    );
  });
  els.batchFolderFilter.addEventListener("keydown", (event) => {
    if (event.key === "ArrowDown" || event.key === "Enter") {
      event.preventDefault();
      els.batchFolderSelect.focus();
    }
  });
  els.batchNewFolderBtn.addEventListener("click", () => {
    els.batchNewFolderRow.hidden = !els.batchNewFolderRow.hidden;
    if (!els.batchNewFolderRow.hidden) els.batchNewFolderInput.focus();
  });
  els.batchNewFolderSave.addEventListener("click", () =>
    void createInlineFolder(
      els.batchNewFolderInput,
      els.batchNewFolderRow,
      els.batchFolderSelect,
      els.batchFeedback,
      els.batchFolderSelect.value,
    ),
  );

  // Preferences listeners
  els.prefsBackBtn.addEventListener("click", () => {
    if (state.recordingShortcutAction) {
      state.recordingShortcutAction = null;
      renderShortcutsList();
    }
    showView("main");
  });

  els.prefLanguage.addEventListener("change", () => {
    const language = els.prefLanguage.value;
    applyLanguage(language);
    void updatePreference({ language });
  });

  els.prefAltRightClick.addEventListener("change", () => {
    void updatePreference({ altRightClickSave: els.prefAltRightClick.checked });
  });

  els.prefAskWhere.addEventListener("change", () => {
    void updatePreference({ askWhereToSave: els.prefAskWhere.checked });
  });

  els.prefDownloadBrowser.addEventListener("change", () => {
    void updatePreference({ downloadViaBrowser: els.prefDownloadBrowser.checked });
  });

  els.prefRetina.addEventListener("change", () => {
    void updatePreference({ retinaCapture: els.prefRetina.checked });
  });

  els.prefScrollDelay.addEventListener("change", () => {
    const clamped = clampScrollDelay(els.prefScrollDelay.value);
    els.prefScrollDelay.value = String(clamped);
    void updatePreference({ scrollDelaySec: clamped });
  });

  els.connLocalReconnect.addEventListener("click", () => void refreshConnection());
  els.connRemoteForm.addEventListener("submit", (e) => void handleSaveRemote(e));

  els.toggleTokenBtn.addEventListener("click", () => {
    state.accessCodeVisible = !state.accessCodeVisible;
    renderAccessCodeVisibility();
  });

  els.prefFolderFilter.addEventListener("input", () => {
    state.prefFolderQuery = els.prefFolderFilter.value;
    populateFolderSelect(
      els.prefFolderSelect,
      state.folders,
      els.prefFolderSelect.value,
      state.prefFolderQuery,
    );
  });
  els.prefFolderFilter.addEventListener("keydown", (event) => {
    if (event.key === "ArrowDown" || event.key === "Enter") {
      event.preventDefault();
      els.prefFolderSelect.focus();
    }
  });
  els.prefFolderSelect.addEventListener("change", () => {
    void updatePreference({ folderId: els.prefFolderSelect.value });
  });
  els.refreshFoldersBtn.addEventListener("click", () => void refreshConnection());
  els.prefNewFolderBtn.addEventListener("click", () => {
    els.prefNewFolderRow.hidden = !els.prefNewFolderRow.hidden;
    if (!els.prefNewFolderRow.hidden) els.prefNewFolderInput.focus();
  });
  els.prefNewFolderSave.addEventListener("click", () =>
    void createInlineFolder(
      els.prefNewFolderInput,
      els.prefNewFolderRow,
      els.prefFolderSelect,
      els.prefsConnFeedback,
      els.prefFolderSelect.value,
    ),
  );

  els.prefDefaultTags.addEventListener("input", () => {
    void updatePreference({ defaultTags: els.prefDefaultTags.value });
  });

  els.resetShortcutsBtn.addEventListener("click", async () => {
    state.recordingShortcutAction = null;
    clearFeedback(els.prefsShortcutsFeedback);
    await updatePreference({ shortcuts: { ...DEFAULT_SHORTCUTS } });
    if (state.shortcutCapabilities?.canResetCommands) {
      const res = await sendRuntimeMessage({ type: "suzaku:reset-commands" });
      if (res && res.ok) {
        if (res.commands) {
          state.browserCommands = res.commands;
        }
      } else {
        if (res?.commands) {
          state.browserCommands = res.commands;
        }
        showLocalizedFeedback(els.prefsShortcutsFeedback, "error", "prefs.shortcutResetFailed");
      }
    }
    renderShortcutsList();
  });

  els.openBrowserShortcutsBtn.addEventListener("click", () => {
    void handleOpenBrowserShortcuts();
  });

  els.downloadDebugBtn.addEventListener("click", () => void handleDownloadDebugReport());

  if (ext.runtime?.onMessage) {
    ext.runtime.onMessage.addListener((message) => {
      if (
        message &&
        message.type === "suzaku:batch-progress" &&
        state.batchBusy &&
        message.batchId &&
        message.batchId === state.activeBatchId
      ) {
        state.batchProgress = {
          fetched: message.fetched ?? 0,
          uploaded: message.uploaded ?? 0,
          total: message.total ?? 0,
        };
        updateBatchCounters();
      }
    });
  }

  await refreshConnection();
}

void init();
