// Pure, zero-dependency helpers shared by the extension background worker, popup UI, and Node tests.

export const DEFAULT_SERVER_URL = "http://127.0.0.1:47120";
export const LOCAL_SERVER_CANDIDATES = Object.freeze([
  "http://127.0.0.1:47120",
  "http://localhost:47120",
]);
export const MAX_BATCH_SIZE = 100;
export const MAX_HEADER_VALUE_LEN = 8192;
export const MAX_NAME_LEN = 180;
export const MIN_SCROLL_DELAY_SEC = 0.1;
export const MAX_SCROLL_DELAY_SEC = 5.0;
export const DEFAULT_SCROLL_DELAY_SEC = 0.5;
export const MAX_DIAGNOSTIC_LOGS = 100;
export const MAX_RECENT_FOLDERS = 12;

export const CONNECTION_MODES = Object.freeze(["local", "remote"]);
export const THEMES = Object.freeze(["light", "dark", "system"]);
export const DRAG_MODES = Object.freeze(["popup", "bottom", "disabled"]);
export const SCREENSHOT_FORMATS = Object.freeze(["png", "jpeg"]);
export const SUPPORTED_LANGUAGES = Object.freeze(["auto", "en", "ja", "zh", "de"]);

export const DEFAULT_SHORTCUTS = Object.freeze({
  saveBookmark: "Alt+0",
  batchSave: "Alt+1",
  captureArea: "Alt+2",
  captureVisible: "Alt+3",
  capturePage: "Alt+4",
});

export const SHORTCUT_ACTIONS = Object.freeze([
  "saveBookmark",
  "batchSave",
  "captureArea",
  "captureVisible",
  "capturePage",
]);

/** Actions whose shortcuts must be triggered via `manifest.json` `commands` so MV3 grants `activeTab`. */
export const BROWSER_COMMAND_ONLY_ACTIONS = Object.freeze([
  "captureArea",
  "captureVisible",
  "capturePage",
]);

export const ACTION_TO_COMMAND_NAME = Object.freeze({
  saveBookmark: "save-bookmark",
  batchSave: "batch-save",
  captureArea: "capture-area",
  captureVisible: "capture-visible",
  capturePage: "capture-page",
});

export const COMMAND_NAME_TO_ACTION = Object.freeze({
  "save-bookmark": "saveBookmark",
  "batch-save": "batchSave",
  "capture-area": "captureArea",
  "capture-visible": "captureVisible",
  "capture-page": "capturePage",
});

export const FORWARDED_HEADERS = new Set([
  "referer",
  "user-agent",
  "cookie",
  "accept",
  "accept-language",
  "origin",
]);

export const DEFAULT_SETTINGS = Object.freeze({
  connectionMode: "local",
  serverUrl: DEFAULT_SERVER_URL,
  token: "",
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
  scrollDelaySec: DEFAULT_SCROLL_DELAY_SEC,
  shortcuts: DEFAULT_SHORTCUTS,
  recentFolderIds: Object.freeze([]),
});

const CONTROL_CHAR_RE = /[\u0000-\u0008\u000a-\u001f\u007f]/;
const LOOPBACK_HOSTS = new Set(["localhost", "127.0.0.1", "::1", "[::1]"]);
const MODIFIER_ORDER = Object.freeze(["Ctrl", "Alt", "Shift", "Meta"]);
const IGNORED_SOLO_KEYS = new Set(["Control", "Alt", "Shift", "Meta", "Dead", "Unidentified"]);

/**
 * Clamps and rounds the full-page capture scroll delay (in seconds) to `[0.1, 5.0]`.
 */
export function clampScrollDelay(raw) {
  const num = typeof raw === "number" ? raw : Number.parseFloat(String(raw ?? ""));
  if (!Number.isFinite(num)) {
    return DEFAULT_SCROLL_DELAY_SEC;
  }
  const clamped = Math.min(MAX_SCROLL_DELAY_SEC, Math.max(MIN_SCROLL_DELAY_SEC, num));
  return Math.round(clamped * 10) / 10;
}

/**
 * Normalizes a persisted settings object against `DEFAULT_SETTINGS`, ensuring every preference
 * has a valid type and enum value.
 */
export function normalizeSettings(raw) {
  const input = raw && typeof raw === "object" ? raw : {};

  // Migrate legacy setups that configured a non-loopback serverUrl before `connectionMode` existed.
  let connectionMode = CONNECTION_MODES.includes(input.connectionMode)
    ? input.connectionMode
    : null;
  if (!connectionMode) {
    if (typeof input.serverUrl === "string" && input.serverUrl.trim()) {
      try {
        connectionMode = isLoopbackServerUrl(input.serverUrl) ? "local" : "remote";
      } catch {
        connectionMode = "local";
      }
    } else {
      connectionMode = "local";
    }
  }

  const rawShortcuts = input.shortcuts && typeof input.shortcuts === "object" ? input.shortcuts : {};
  const shortcuts = {};
  for (const action of SHORTCUT_ACTIONS) {
    const normalized = normalizeShortcut(rawShortcuts[action]);
    shortcuts[action] = normalized || DEFAULT_SHORTCUTS[action];
  }

  const recentFolderIds = [];
  if (Array.isArray(input.recentFolderIds)) {
    const seen = new Set();
    for (const id of input.recentFolderIds) {
      if (typeof id !== "string") continue;
      const trimmed = id.trim();
      if (!trimmed || seen.has(trimmed)) continue;
      seen.add(trimmed);
      recentFolderIds.push(trimmed);
      if (recentFolderIds.length >= MAX_RECENT_FOLDERS) break;
    }
  }

  return {
    connectionMode,
    serverUrl:
      typeof input.serverUrl === "string" && input.serverUrl.trim()
        ? input.serverUrl.trim()
        : DEFAULT_SERVER_URL,
    token: typeof input.token === "string" ? input.token.trim() : "",
    folderId: typeof input.folderId === "string" ? input.folderId.trim() : "",
    defaultTags: typeof input.defaultTags === "string" ? input.defaultTags : "",
    theme: THEMES.includes(input.theme) ? input.theme : DEFAULT_SETTINGS.theme,
    language: SUPPORTED_LANGUAGES.includes(input.language)
      ? input.language
      : DEFAULT_SETTINGS.language,
    dragMode: DRAG_MODES.includes(input.dragMode) ? input.dragMode : DEFAULT_SETTINGS.dragMode,
    altRightClickSave:
      typeof input.altRightClickSave === "boolean"
        ? input.altRightClickSave
        : DEFAULT_SETTINGS.altRightClickSave,
    askWhereToSave: Boolean(input.askWhereToSave),
    downloadViaBrowser: Boolean(input.downloadViaBrowser),
    screenshotFormat: SCREENSHOT_FORMATS.includes(input.screenshotFormat)
      ? input.screenshotFormat
      : DEFAULT_SETTINGS.screenshotFormat,
    retinaCapture:
      typeof input.retinaCapture === "boolean"
        ? input.retinaCapture
        : DEFAULT_SETTINGS.retinaCapture,
    scrollDelaySec: clampScrollDelay(input.scrollDelaySec),
    shortcuts,
    recentFolderIds,
  };
}

/**
 * Returns ONLY non-secret preferences safe to send into webpage content scripts.
 * Strictly omits `token`, `serverUrl`, and `connectionMode`.
 */
export function pickContentSettings(settings) {
  const normalized = normalizeSettings(settings);
  return {
    folderId: normalized.folderId,
    defaultTags: normalized.defaultTags,
    theme: normalized.theme,
    language: normalized.language,
    dragMode: normalized.dragMode,
    altRightClickSave: normalized.altRightClickSave,
    askWhereToSave: normalized.askWhereToSave,
    downloadViaBrowser: normalized.downloadViaBrowser,
    screenshotFormat: normalized.screenshotFormat,
    retinaCapture: normalized.retinaCapture,
    scrollDelaySec: normalized.scrollDelaySec,
    shortcuts: { ...normalized.shortcuts },
    recentFolderIds: [...normalized.recentFolderIds],
  };
}

/**
 * Strips credentials, query strings, and fragments from a page URL before recording it into
 * diagnostic logs so URL tokens or session parameters are never persisted in logs.
 */
export function sanitizeUrlForLog(raw) {
  if (typeof raw !== "string" || !raw.trim()) {
    return "(empty)";
  }
  try {
    const parsed = new URL(raw.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return `(${parsed.protocol})`;
    }
    return `${parsed.protocol}//${parsed.host}${parsed.pathname}`;
  } catch {
    return "(invalid-url)";
  }
}

/**
 * Prepends `folderId` to an MRU list of folder IDs (deduplicated, capped at `max`).
 */
export function recordRecentFolderId(recentFolderIds, folderId, max = MAX_RECENT_FOLDERS) {
  const clean = typeof folderId === "string" ? folderId.trim() : "";
  const existing = Array.isArray(recentFolderIds) ? recentFolderIds : [];
  if (!clean) {
    return existing.slice(0, max);
  }
  const out = [clean];
  for (const id of existing) {
    if (typeof id === "string" && id.trim() && id.trim() !== clean) {
      out.push(id.trim());
      if (out.length >= max) break;
    }
  }
  return out;
}

/**
 * Orders unlocked folders for quick-drop lists: default folder and recent folders first,
 * followed by remaining unlocked folders in tree order.
 */
export function orderFoldersForQuickDrop(flattenedFolders, recentFolderIds = [], defaultFolderId = "") {
  if (!Array.isArray(flattenedFolders)) {
    return [];
  }
  const unlocked = flattenedFolders.filter((f) => f && !f.isLocked);
  const byId = new Map(unlocked.map((f) => [f.id, f]));
  const ordered = [];
  const placed = new Set();

  const pushIfUnlocked = (id) => {
    if (typeof id !== "string" || !id.trim()) return;
    const folder = byId.get(id.trim());
    if (folder && !placed.has(folder.id)) {
      placed.add(folder.id);
      ordered.push(folder);
    }
  };

  pushIfUnlocked(defaultFolderId);
  if (Array.isArray(recentFolderIds)) {
    for (const id of recentFolderIds) {
      pushIfUnlocked(id);
    }
  }
  for (const folder of unlocked) {
    if (!placed.has(folder.id)) {
      placed.add(folder.id);
      ordered.push(folder);
    }
  }
  return ordered;
}

/**
 * Validates and normalizes a shortcut combo such as `"Alt+0"` or `"Ctrl+Shift+S"`.
 * Requires at least one modifier key plus a non-modifier key.
 */
export function normalizeShortcut(raw) {
  if (typeof raw !== "string") {
    return null;
  }
  const parts = raw
    .split("+")
    .map((p) => p.trim())
    .filter(Boolean);
  if (parts.length < 2) {
    return null;
  }
  const mods = new Set();
  let mainKey = null;
  for (const part of parts) {
    const lower = part.toLowerCase();
    if (lower === "ctrl" || lower === "control") {
      mods.add("Ctrl");
    } else if (lower === "alt" || lower === "option") {
      mods.add("Alt");
    } else if (lower === "shift") {
      mods.add("Shift");
    } else if (lower === "meta" || lower === "cmd" || lower === "command" || lower === "super") {
      mods.add("Meta");
    } else {
      if (mainKey !== null) {
        return null;
      }
      mainKey = canonicalKeyName(part);
    }
  }
  if (!mainKey || mods.size === 0) {
    return null;
  }
  const orderedMods = MODIFIER_ORDER.filter((m) => mods.has(m));
  return [...orderedMods, mainKey].join("+");
}

function canonicalKeyName(rawKey, code = "") {
  if (typeof code === "string") {
    if (/^Digit[0-9]$/.test(code)) {
      return code.slice(5);
    }
    if (/^Key[A-Z]$/.test(code)) {
      return code.slice(3);
    }
    if (/^F([1-9]|1[0-2])$/.test(code)) {
      return code;
    }
  }
  if (rawKey === " ") return "Space";
  if (typeof rawKey !== "string" || !rawKey.trim()) {
    return null;
  }
  const trimmed = rawKey.trim();
  if (IGNORED_SOLO_KEYS.has(trimmed)) {
    return null;
  }
  if (trimmed.length === 1) {
    return trimmed.toUpperCase();
  }
  if (/^f([1-9]|1[0-2])$/i.test(trimmed)) {
    return trimmed.toUpperCase();
  }
  return trimmed[0].toUpperCase() + trimmed.slice(1);
}

/**
 * Converts a DOM KeyboardEvent (or plain object in tests) into a canonical shortcut string,
 * or `null` if no valid modifier + main key combination is present.
 */
export function eventToShortcut(eventLike) {
  if (!eventLike || typeof eventLike !== "object") {
    return null;
  }
  if (IGNORED_SOLO_KEYS.has(eventLike.key)) {
    return null;
  }
  const mods = [];
  if (eventLike.ctrlKey) mods.push("Ctrl");
  if (eventLike.altKey) mods.push("Alt");
  if (eventLike.shiftKey) mods.push("Shift");
  if (eventLike.metaKey) mods.push("Meta");
  if (mods.length === 0) {
    return null;
  }
  const mainKey = canonicalKeyName(eventLike.key, eventLike.code);
  if (!mainKey) {
    return null;
  }
  return [...mods, mainKey].join("+");
}

/**
 * Returns `true` when a keyboard event originated inside an editable input or contentEditable node.
 */
export function isEditableTarget(target) {
  if (!target || typeof target !== "object") {
    return false;
  }
  if (target.isContentEditable) {
    return true;
  }
  const tag = typeof target.tagName === "string" ? target.tagName.toUpperCase() : "";
  return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT";
}

/**
 * Matches a keyboard event against configured shortcuts and returns the action name or `null`.
 */
export function matchShortcutAction(eventLike, shortcuts = DEFAULT_SHORTCUTS) {
  if (!eventLike || isEditableTarget(eventLike.target)) {
    return null;
  }
  const pressed = eventToShortcut(eventLike);
  if (!pressed) {
    return null;
  }
  const map = shortcuts && typeof shortcuts === "object" ? shortcuts : DEFAULT_SHORTCUTS;
  for (const action of SHORTCUT_ACTIONS) {
    const expected = normalizeShortcut(map[action] ?? DEFAULT_SHORTCUTS[action]);
    if (expected && expected === pressed) {
      return action;
    }
  }
  return null;
}

function serverUrlError(message, code) {
  const err = new Error(message);
  err.code = code;
  return err;
}

/**
 * Validates and normalizes a Suzaku daemon base URL (e.g. `http://127.0.0.1:47120` or
 * `https://media.example.ts.net`). Rejects credentials, non-root paths, queries, and fragments.
 */
export function normalizeServerUrl(raw) {
  if (typeof raw !== "string") {
    throw serverUrlError("Server URL must be a string.", "SERVER_URL_INVALID");
  }
  const trimmed = raw.trim();
  if (!trimmed) {
    throw serverUrlError("Server URL is required.", "SERVER_URL_REQUIRED");
  }
  let parsed;
  try {
    parsed = new URL(trimmed);
  } catch {
    throw serverUrlError("Server URL is not a valid URL.", "SERVER_URL_INVALID");
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw serverUrlError("Server URL must use http:// or https://.", "SERVER_URL_INVALID");
  }
  if (parsed.username || parsed.password) {
    throw serverUrlError("Server URL must not include embedded credentials.", "SERVER_URL_CREDENTIALS");
  }
  if (!parsed.hostname) {
    throw serverUrlError("Server URL must include a hostname.", "SERVER_URL_INVALID");
  }
  if (parsed.pathname && parsed.pathname !== "/") {
    throw serverUrlError("Server URL must point to the daemon root (no path).", "SERVER_URL_ROOT_ONLY");
  }
  if (parsed.search || parsed.hash) {
    throw serverUrlError("Server URL must not include a query string or fragment.", "SERVER_URL_ROOT_ONLY");
  }
  return `${parsed.protocol}//${parsed.host}`;
}

/**
 * Returns `true` when the normalized server URL targets loopback (`localhost`, `127.0.0.1`, `[::1]`).
 */
export function isLoopbackServerUrl(raw) {
  const normalized = normalizeServerUrl(raw);
  const { hostname } = new URL(normalized);
  return LOOPBACK_HOSTS.has(hostname.toLowerCase());
}

/**
 * The default loopback endpoints use the daemon's extension CORS policy.
 * Asking Chromium for host access here would suppress Origin on GET requests.
 */
export function isLocalCorsServerUrl(raw) {
  const normalized = normalizeServerUrl(raw);
  const { protocol, hostname } = new URL(normalized);
  const host = hostname.toLowerCase();
  return protocol === "http:" && (host === "127.0.0.1" || host === "localhost");
}

/**
 * Computes a WebExtension host-permission match pattern (`scheme://host/*`, without port)
 * suitable for `permissions.request({ origins: [...] })`.
 */
export function serverOriginMatchPattern(raw) {
  const normalized = normalizeServerUrl(raw);
  const { protocol, hostname } = new URL(normalized);
  return `${protocol}//${hostname}/*`;
}

/**
 * Returns a sanitized `protocol//host` representation for debug reports (never includes path,
 * query, fragment, or embedded credentials).
 */
export function sanitizeServerUrlForDebug(raw) {
  if (typeof raw !== "string" || !raw.trim()) {
    return null;
  }
  try {
    const parsed = new URL(raw.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return "(unsupported-scheme)";
    }
    return `${parsed.protocol}//${parsed.host}`;
  } catch {
    return "(invalid-url)";
  }
}

/**
 * Validates a capture target URL (`http(s):` or optionally base64 `data:`), stripping any
 * embedded `user:password@` credentials before it is sent to the daemon.
 */
export function sanitizeCaptureUrl(raw, { allowDataUrl = true } = {}) {
  if (typeof raw !== "string") {
    throw new Error("Capture URL is required.");
  }
  const trimmed = raw.trim();
  if (!trimmed) {
    throw new Error("Capture URL is required.");
  }
  if (CONTROL_CHAR_RE.test(trimmed)) {
    throw new Error("Capture URL contains invalid control characters.");
  }
  if (trimmed.slice(0, 5).toLowerCase() === "data:") {
    if (!allowDataUrl) {
      throw new Error("Only http:// and https:// URLs are supported here.");
    }
    const comma = trimmed.indexOf(",");
    if (comma === -1) {
      throw new Error("Invalid data: URL (missing comma separator).");
    }
    const meta = trimmed.slice(5, comma).toLowerCase();
    const payload = trimmed.slice(comma + 1).trim();
    if (!meta.includes(";base64") || !payload) {
      throw new Error("Only non-empty base64 data: URLs can be captured.");
    }
    return trimmed;
  }

  let parsed;
  try {
    parsed = new URL(trimmed);
  } catch {
    throw new Error("Capture URL is not a valid URL.");
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error(`Unsupported URL scheme "${parsed.protocol}" (expected http: or https:).`);
  }
  if (!parsed.hostname) {
    throw new Error("Capture URL has no hostname.");
  }
  parsed.username = "";
  parsed.password = "";
  return parsed.toString();
}

/**
 * Returns a credential-free `http(s):` URL string, or `null` when missing or non-HTTP(S).
 */
export function sanitizePageUrl(raw) {
  if (typeof raw !== "string" || !raw.trim()) {
    return null;
  }
  try {
    return sanitizeCaptureUrl(raw, { allowDataUrl: false });
  } catch {
    return null;
  }
}

/**
 * Sanitizes an HTTP `Referer` header value: must be `http(s):`, strips credentials and `#fragment`,
 * and enforces the daemon's header length limit.
 */
export function sanitizeReferer(raw) {
  const clean = sanitizePageUrl(raw);
  if (!clean) {
    return null;
  }
  const parsed = new URL(clean);
  parsed.hash = "";
  const value = parsed.toString();
  if (value.length > MAX_HEADER_VALUE_LEN || CONTROL_CHAR_RE.test(value)) {
    return null;
  }
  return value;
}

/**
 * Filters and validates optional download headers to the exact allowlist `phoenixd` forwards
 * (`Referer`, `User-Agent`, `Cookie`, `Accept`, `Accept-Language`, `Origin`).
 */
export function sanitizeHeaders(headers) {
  if (!headers || typeof headers !== "object" || Array.isArray(headers)) {
    return undefined;
  }
  const out = {};
  let count = 0;
  for (const [rawKey, rawVal] of Object.entries(headers)) {
    if (typeof rawVal !== "string") {
      continue;
    }
    const keyLower = rawKey.trim().toLowerCase();
    if (!FORWARDED_HEADERS.has(keyLower)) {
      continue;
    }
    let val = rawVal.trim();
    if (!val || val.length > MAX_HEADER_VALUE_LEN || CONTROL_CHAR_RE.test(val)) {
      continue;
    }
    if (keyLower === "referer") {
      const cleanReferer = sanitizeReferer(val);
      if (!cleanReferer) {
        continue;
      }
      val = cleanReferer;
    }
    const canonicalKey = canonicalHeaderName(keyLower);
    out[canonicalKey] = val;
    count += 1;
  }
  return count > 0 ? out : undefined;
}

function canonicalHeaderName(lower) {
  switch (lower) {
    case "referer":
      return "Referer";
    case "user-agent":
      return "User-Agent";
    case "cookie":
      return "Cookie";
    case "accept":
      return "Accept";
    case "accept-language":
      return "Accept-Language";
    case "origin":
      return "Origin";
    default:
      return lower;
  }
}

/**
 * Parses comma- or newline-separated tags (or a string array) into a deduplicated array of tags.
 */
export function parseTagsInput(raw) {
  const parts = Array.isArray(raw)
    ? raw
    : typeof raw === "string"
      ? raw.split(/[,\n]/g)
      : [];
  const seen = new Set();
  const tags = [];
  for (const entry of parts) {
    if (typeof entry !== "string") {
      continue;
    }
    const clean = entry.replace(/[\r\n\t]+/g, " ").trim();
    if (!clean) {
      continue;
    }
    const folded = clean.toLowerCase();
    if (seen.has(folded)) {
      continue;
    }
    seen.add(folded);
    tags.push(clean);
  }
  return tags;
}

/**
 * Derives a clean item display name from an explicit fallback or the URL path.
 */
export function inferItemName(url, fallbackName = "") {
  if (typeof fallbackName === "string") {
    const cleanFallback = fallbackName
      .replace(/[\u0000-\u001f\u007f]+/g, " ")
      .replace(/\s+/g, " ")
      .trim()
      .slice(0, MAX_NAME_LEN);
    if (cleanFallback) {
      return cleanFallback;
    }
  }
  if (typeof url === "string") {
    const trimmed = url.trim();
    if (trimmed.slice(0, 5).toLowerCase() === "data:") {
      return "captured-media";
    }
    try {
      const parsed = new URL(trimmed);
      const segments = parsed.pathname.split("/").filter(Boolean);
      const last = segments.length > 0 ? segments[segments.length - 1] : "";
      if (last) {
        let decoded = last;
        try {
          decoded = decodeURIComponent(last);
        } catch {
          // Keep raw segment if percent-encoding is malformed.
        }
        const dot = decoded.lastIndexOf(".");
        const stem = dot > 0 ? decoded.slice(0, dot) : decoded;
        const cleanStem = stem
          .replace(/[\u0000-\u001f\u007f]+/g, " ")
          .replace(/\s+/g, " ")
          .trim()
          .slice(0, MAX_NAME_LEN);
        if (cleanStem) {
          return cleanStem;
        }
      }
      if (parsed.hostname) {
        return parsed.hostname.slice(0, MAX_NAME_LEN);
      }
    } catch {
      // Fall through to default name.
    }
  }
  return "capture";
}

/**
 * Constructs a `POST /api/folder/create` payload.
 */
export function buildCreateFolderPayload({ folderName, parent } = {}) {
  const cleanName =
    typeof folderName === "string"
      ? folderName
          .replace(/[\u0000-\u001f\u007f]+/g, " ")
          .replace(/\s+/g, " ")
          .trim()
          .slice(0, MAX_NAME_LEN)
      : "";
  if (!cleanName) {
    const err = new Error("Folder name is required.");
    err.code = "FOLDER_NAME_REQUIRED";
    throw err;
  }
  const payload = { folderName: cleanName };
  if (typeof parent === "string" && parent.trim()) {
    payload.parent = parent.trim();
  }
  return payload;
}

/**
 * Constructs a `POST /api/item/addFromURL` payload matching `phoenixd`'s Eagle-compatible schema.
 */
export function buildAddFromUrlPayload({
  url,
  name,
  website,
  tags,
  folderId,
  referer,
  headers,
  annotation,
  star,
} = {}) {
  const cleanUrl = sanitizeCaptureUrl(url, { allowDataUrl: true });
  const cleanWebsite = sanitizePageUrl(website);
  const cleanName = inferItemName(cleanUrl, name);
  const cleanTags = parseTagsInput(tags);
  const mergedHeaders = { ...(headers && typeof headers === "object" ? headers : {}) };
  const refererCandidate = referer ?? cleanWebsite;
  if (refererCandidate && !Object.keys(mergedHeaders).some((k) => k.toLowerCase() === "referer")) {
    mergedHeaders.Referer = refererCandidate;
  }
  const cleanHeaders = sanitizeHeaders(mergedHeaders);

  const payload = {
    url: cleanUrl,
    name: cleanName,
  };
  if (cleanWebsite) {
    payload.website = cleanWebsite;
  }
  if (cleanTags.length > 0) {
    payload.tags = cleanTags;
  }
  if (typeof folderId === "string" && folderId.trim()) {
    payload.folderId = folderId.trim();
  }
  if (cleanHeaders) {
    payload.headers = cleanHeaders;
  }
  if (typeof annotation === "string" && annotation.trim()) {
    payload.annotation = annotation.trim();
  }
  if (Number.isInteger(star) && star >= 0 && star <= 5) {
    payload.star = star;
  }
  return payload;
}

/**
 * Constructs a `POST /api/item/addBookmark` payload. Only `http://` and `https://` URLs are allowed.
 */
export function buildAddBookmarkPayload({
  url,
  name,
  base64,
  tags,
  folderId,
  annotation,
  star,
} = {}) {
  const cleanUrl = sanitizeCaptureUrl(url, { allowDataUrl: false });
  const cleanName = inferItemName(cleanUrl, name);
  const cleanTags = parseTagsInput(tags);

  const payload = {
    url: cleanUrl,
    name: cleanName,
  };
  if (typeof base64 === "string" && base64.trim()) {
    payload.base64 = base64.trim();
  }
  if (cleanTags.length > 0) {
    payload.tags = cleanTags;
  }
  if (typeof folderId === "string" && folderId.trim()) {
    payload.folderId = folderId.trim();
  }
  if (typeof annotation === "string" && annotation.trim()) {
    payload.annotation = annotation.trim();
  }
  if (Number.isInteger(star) && star >= 0 && star <= 5) {
    payload.star = star;
  }
  return payload;
}

/**
 * Splits a list of items into chunks that respect `phoenixd`'s `/api/item/addFromURLs` limit (100).
 */
export function chunkBatchItems(items, maxBatchSize = MAX_BATCH_SIZE) {
  if (!Array.isArray(items)) {
    throw new Error("Batch items must be an array.");
  }
  if (!Number.isInteger(maxBatchSize) || maxBatchSize < 1) {
    throw new Error("maxBatchSize must be a positive integer.");
  }
  const chunks = [];
  for (let i = 0; i < items.length; i += maxBatchSize) {
    chunks.push(items.slice(i, i + maxBatchSize));
  }
  return chunks;
}

/**
 * Builds a single `POST /api/item/addFromURLs` request body (enforcing 1..=100 items).
 */
export function buildAddFromUrlsPayload(items, { folderId } = {}) {
  if (!Array.isArray(items) || items.length === 0) {
    throw new Error("At least one item is required for batch capture.");
  }
  if (items.length > MAX_BATCH_SIZE) {
    throw new Error(`Batch request exceeds maximum of ${MAX_BATCH_SIZE} items.`);
  }
  const cleanFolderId = typeof folderId === "string" && folderId.trim() ? folderId.trim() : null;
  const normalizedItems = items.map((item) => {
    const built = buildAddFromUrlPayload(item);
    if (cleanFolderId && built.folderId === cleanFolderId) {
      delete built.folderId;
    }
    return built;
  });
  const payload = { items: normalizedItems };
  if (cleanFolderId) {
    payload.folderId = cleanFolderId;
  }
  return payload;
}

/**
 * Converts `/api/folder/list` output into a depth-first, cycle-safe indented list for `<select>`.
 */
export function flattenFolderTree(folders) {
  if (!Array.isArray(folders)) {
    return [];
  }
  const byId = new Map();
  for (const folder of folders) {
    if (!folder || folder.id == null) {
      continue;
    }
    const id = String(folder.id);
    byId.set(id, {
      id,
      name: typeof folder.name === "string" && folder.name.trim() ? folder.name.trim() : id,
      parentId:
        folder.parent != null
          ? String(folder.parent)
          : folder.parentId != null
            ? String(folder.parentId)
            : null,
      itemCount: Number.isFinite(folder.itemCount) ? folder.itemCount : 0,
      isLocked: Boolean(folder.isLocked),
    });
  }

  const childrenMap = new Map();
  const roots = [];
  for (const folder of byId.values()) {
    if (folder.parentId && folder.parentId !== folder.id && byId.has(folder.parentId)) {
      const list = childrenMap.get(folder.parentId) ?? [];
      list.push(folder);
      childrenMap.set(folder.parentId, list);
    } else {
      roots.push(folder);
    }
  }

  const out = [];
  const visited = new Set();
  const visit = (folder, depth) => {
    if (visited.has(folder.id)) {
      return;
    }
    visited.add(folder.id);
    const prefix = depth > 0 ? `${"\u2014 ".repeat(Math.min(depth, 6))}` : "";
    const lockSuffix = folder.isLocked ? " (locked)" : "";
    out.push({
      ...folder,
      depth,
      label: `${prefix}${folder.name}${lockSuffix}`,
    });
    const children = childrenMap.get(folder.id) ?? [];
    for (const child of children) {
      visit(child, depth + 1);
    }
  };

  for (const root of roots) {
    visit(root, 0);
  }
  // Include any cycle members that were unreachable from roots.
  for (const folder of byId.values()) {
    if (!visited.has(folder.id)) {
      visit(folder, 0);
    }
  }
  return out;
}

/**
 * Resolves a persisted destination `folderId` against the current flattened folder list.
 * Locked or deleted folders are rejected and flagged so callers clear the stale persisted ID.
 */
export function resolveSelectedFolderId(flattenedFolders, savedFolderId) {
  const previous = typeof savedFolderId === "string" ? savedFolderId.trim() : "";
  if (!previous) {
    return { selectedFolderId: "", shouldClear: false };
  }
  const match = Array.isArray(flattenedFolders)
    ? flattenedFolders.find((folder) => folder && folder.id === previous && !folder.isLocked)
    : null;
  if (match) {
    return { selectedFolderId: previous, shouldClear: false };
  }
  return { selectedFolderId: "", shouldClear: true };
}

/**
 * Filters a flattened folder list for searchable pickers in large libraries.
 * Keeps the currently selected unlocked folder reachable even when the unfiltered list is capped,
 * and lifts the low display cap when the user actively filters by text.
 */
export function filterFoldersForPicker(
  folders,
  query = "",
  selectedId = "",
  { includeLocked = true, maxUnfiltered = 200, maxFiltered = 500 } = {},
) {
  const list = Array.isArray(folders) ? folders : [];
  const q = typeof query === "string" ? query.trim().toLowerCase() : "";
  const matched = [];
  for (const folder of list) {
    if (!folder || folder.id == null) continue;
    if (!includeLocked && folder.isLocked) continue;
    if (q) {
      const name = String(folder.name || "").toLowerCase();
      const label = String(folder.label || "").toLowerCase();
      if (!name.includes(q) && !label.includes(q)) continue;
    }
    matched.push(folder);
  }
  const limit = q ? maxFiltered : maxUnfiltered;
  const truncated = Number.isFinite(limit) && limit > 0 && matched.length > limit;
  const visible = truncated ? matched.slice(0, limit) : matched;
  if (selectedId && !visible.some((f) => f.id === selectedId)) {
    const selected = list.find((f) => f && f.id === selectedId && (includeLocked || !f.isLocked));
    if (selected) {
      visible.unshift(selected);
    }
  }
  return {
    folders: visible,
    totalMatches: matched.length,
    truncated,
  };
}

const BEARER_HEADER_RE = /Bearer\s+[A-Za-z0-9._~+/-]+=*/gi;

/**
 * Redacts the configured bearer token (and any `Bearer <token>` header fragments) from any text.
 */
export function redactSecret(text, token) {
  let message = String(text ?? "");
  if (typeof token === "string" && token.length >= 4) {
    message = message.split(token).join("[REDACTED]");
  }
  message = message.replace(BEARER_HEADER_RE, "Bearer [REDACTED]");
  return message;
}

/**
 * Appends a sanitized diagnostic log entry to a bounded ring buffer.
 */
export function appendDiagnosticLog(
  logs,
  { level = "info", event = "log", detail = "", timestamp = new Date().toISOString() } = {},
  { token = "", maxEntries = MAX_DIAGNOSTIC_LOGS } = {},
) {
  const list = Array.isArray(logs) ? logs.slice(-(maxEntries - 1)) : [];
  list.push({
    timestamp: String(timestamp),
    level: String(level),
    event: redactSecret(event, token),
    detail: redactSecret(detail, token),
  });
  return list;
}

/**
 * Builds a strictly sanitized debug report JSON payload (never includes bearer tokens or
 * Authorization headers).
 */
export function buildDebugReport({
  manifest = null,
  settings = DEFAULT_SETTINGS,
  connectionStatus = null,
  logs = [],
  generatedAt = new Date().toISOString(),
} = {}) {
  const normalized = normalizeSettings(settings);
  const secret = normalized.token;

  const safeSettings = {
    connectionMode: normalized.connectionMode,
    serverUrl: sanitizeServerUrlForDebug(normalized.serverUrl),
    hasBearerToken: Boolean(secret),
    folderIdConfigured: Boolean(normalized.folderId),
    defaultTagsCount: parseTagsInput(normalized.defaultTags).length,
    theme: normalized.theme,
    language: normalized.language,
    dragMode: normalized.dragMode,
    altRightClickSave: normalized.altRightClickSave,
    askWhereToSave: normalized.askWhereToSave,
    downloadViaBrowser: normalized.downloadViaBrowser,
    screenshotFormat: normalized.screenshotFormat,
    retinaCapture: normalized.retinaCapture,
    scrollDelaySec: normalized.scrollDelaySec,
    shortcuts: { ...normalized.shortcuts },
  };

  const safeConnection = connectionStatus && typeof connectionStatus === "object"
    ? {
        connected: Boolean(connectionStatus.connected),
        mode: connectionStatus.mode || normalized.connectionMode,
        serverUrl: sanitizeServerUrlForDebug(connectionStatus.serverUrl),
        libraryName: connectionStatus.libraryName
          ? redactSecret(connectionStatus.libraryName, secret)
          : null,
        daemonVersion: connectionStatus.daemonVersion || null,
        lastCheckedAt: connectionStatus.lastCheckedAt || null,
        lastError: connectionStatus.lastError
          ? redactSecret(connectionStatus.lastError, secret)
          : null,
      }
    : null;

  const safeLogs = Array.isArray(logs)
    ? logs.slice(-MAX_DIAGNOSTIC_LOGS).map((entry) => ({
        timestamp: String(entry?.timestamp ?? ""),
        level: String(entry?.level ?? "info"),
        event: redactSecret(entry?.event ?? "", secret),
        detail: redactSecret(entry?.detail ?? "", secret),
      }))
    : [];

  return {
    schema: "suzaku-clipper-debug/v1",
    generatedAt,
    extension: {
      name: manifest?.name || "Suzaku Clipper",
      version: manifest?.version || "unknown",
      manifestVersion: manifest?.manifest_version ?? 3,
      minimumChromeVersion: manifest?.minimum_chrome_version || null,
      geckoMinVersion: manifest?.browser_specific_settings?.gecko?.strict_min_version || null,
    },
    connection: safeConnection,
    settings: safeSettings,
    logs: safeLogs,
  };
}
