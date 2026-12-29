import assert from "node:assert/strict";
import test from "node:test";

import {
  DEFAULT_SETTINGS,
  DEFAULT_SHORTCUTS,
  MAX_BATCH_SIZE,
  appendDiagnosticLog,
  buildAddBookmarkPayload,
  buildAddFromUrlPayload,
  buildAddFromUrlsPayload,
  buildCreateFolderPayload,
  buildDebugReport,
  chunkBatchItems,
  clampScrollDelay,
  eventToShortcut,
  filterFoldersForPicker,
  flattenFolderTree,
  inferItemName,
  isLoopbackServerUrl,
  isLocalCorsServerUrl,
  matchShortcutAction,
  normalizeServerUrl,
  normalizeSettings,
  normalizeShortcut,
  orderFoldersForQuickDrop,
  parseTagsInput,
  pickContentSettings,
  recordRecentFolderId,
  redactSecret,
  resolveSelectedFolderId,
  sanitizeCaptureUrl,
  sanitizeHeaders,
  sanitizeReferer,
  sanitizeServerUrlForDebug,
  sanitizeUrlForLog,
  serverOriginMatchPattern,
} from "../lib/suzaku-core.js";

test("normalizeServerUrl validates and normalizes root daemon URLs", () => {
  assert.equal(normalizeServerUrl("http://127.0.0.1:47120"), "http://127.0.0.1:47120");
  assert.equal(normalizeServerUrl("  http://localhost:47120/  "), "http://localhost:47120");
  assert.equal(normalizeServerUrl("https://suzaku.example.ts.net/"), "https://suzaku.example.ts.net");
  assert.equal(normalizeServerUrl("http://[::1]:47120"), "http://[::1]:47120");

  for (const bad of [
    "",
    "   ",
    "ftp://127.0.0.1:47120",
    "chrome-extension://abcdef",
    "http://user:pass@127.0.0.1:47120",
    "http://127.0.0.1:47120/api",
    "http://127.0.0.1:47120/?token=secret",
    "http://127.0.0.1:47120/#frag",
    "not-a-url",
  ]) {
    assert.throws(() => normalizeServerUrl(bad), `expected rejection for ${bad}`);
  }
});

test("isLoopbackServerUrl, isLocalCorsServerUrl, and serverOriginMatchPattern handle loopback, LAN, and Tailscale", () => {
  assert.equal(isLoopbackServerUrl("http://127.0.0.1:47120"), true);
  assert.equal(isLoopbackServerUrl("http://localhost:47120"), true);
  assert.equal(isLoopbackServerUrl("http://[::1]:47120"), true);
  assert.equal(isLoopbackServerUrl("http://192.168.1.25:47120"), false);
  assert.equal(isLoopbackServerUrl("https://my-box.ts.net"), false);

  assert.equal(isLocalCorsServerUrl("http://127.0.0.1:47120"), true);
  assert.equal(isLocalCorsServerUrl("http://localhost:47120"), true);
  assert.equal(isLocalCorsServerUrl("https://localhost:47120"), false);
  assert.equal(isLocalCorsServerUrl("https://127.0.0.1:47120"), false);
  assert.equal(isLocalCorsServerUrl("http://[::1]:47120"), false);
  assert.equal(isLocalCorsServerUrl("http://192.168.1.25:47120"), false);
  assert.equal(isLocalCorsServerUrl("https://my-box.ts.net"), false);

  assert.equal(serverOriginMatchPattern("http://192.168.1.25:47120"), "http://192.168.1.25/*");
  assert.equal(serverOriginMatchPattern("https://my-box.ts.net:8443"), "https://my-box.ts.net/*");
  assert.equal(serverOriginMatchPattern("http://127.0.0.1:47120"), "http://127.0.0.1/*");
  assert.equal(serverOriginMatchPattern("https://localhost:47120"), "https://localhost/*");
  assert.equal(serverOriginMatchPattern("http://[::1]:47120"), "http://[::1]/*");
});

test("normalizeSettings persists drag mode, preferences, clamps scroll delay, and migrates legacy remote URLs", () => {
  const defaults = normalizeSettings({});
  assert.equal(defaults.connectionMode, "local");
  assert.equal(defaults.dragMode, "popup");
  assert.equal(defaults.altRightClickSave, true);
  assert.equal(defaults.theme, "system");
  assert.equal(defaults.screenshotFormat, "png");
  assert.equal(defaults.retinaCapture, true);
  assert.equal(defaults.scrollDelaySec, 0.5);
  assert.deepEqual(defaults.shortcuts, DEFAULT_SHORTCUTS);

  const custom = normalizeSettings({
    connectionMode: "remote",
    serverUrl: "http://192.168.1.10:47120",
    token: "  tok-123  ",
    theme: "dark",
    language: "ja",
    dragMode: "bottom",
    altRightClickSave: false,
    askWhereToSave: true,
    downloadViaBrowser: true,
    screenshotFormat: "jpeg",
    retinaCapture: false,
    scrollDelaySec: 9.4,
    shortcuts: { captureArea: "ctrl+shift+a", capturePage: "invalid" },
    recentFolderIds: ["f1", "f2", "f1", ""],
  });
  assert.equal(custom.connectionMode, "remote");
  assert.equal(custom.token, "tok-123");
  assert.equal(custom.theme, "dark");
  assert.equal(custom.language, "ja");
  assert.equal(custom.dragMode, "bottom");
  assert.equal(custom.altRightClickSave, false);
  assert.equal(custom.askWhereToSave, true);
  assert.equal(custom.downloadViaBrowser, true);
  assert.equal(custom.screenshotFormat, "jpeg");
  assert.equal(custom.retinaCapture, false);
  assert.equal(custom.scrollDelaySec, 5.0);
  assert.equal(custom.shortcuts.captureArea, "Ctrl+Shift+A");
  assert.equal(custom.shortcuts.capturePage, DEFAULT_SHORTCUTS.capturePage);
  assert.deepEqual(custom.recentFolderIds, ["f1", "f2"]);

  // Legacy migration: existing non-loopback serverUrl without connectionMode becomes "remote".
  const migratedRemote = normalizeSettings({ serverUrl: "https://my-nas.ts.net" });
  assert.equal(migratedRemote.connectionMode, "remote");

  assert.equal(clampScrollDelay(0.01), 0.1);
  assert.equal(clampScrollDelay(0.76), 0.8);
  assert.equal(clampScrollDelay("bad"), 0.5);
});

test("shortcut normalization, macOS Option-key code matching, and editable-target suppression", () => {
  assert.equal(normalizeShortcut("alt+0"), "Alt+0");
  assert.equal(normalizeShortcut("Shift+Ctrl+k"), "Ctrl+Shift+K");
  assert.equal(normalizeShortcut("option+4"), "Alt+4");
  assert.equal(normalizeShortcut("A"), null);
  assert.equal(normalizeShortcut("Alt+"), null);
  assert.equal(eventToShortcut({ ctrlKey: true, key: " ", code: "Space" }), "Ctrl+Space");

  // macOS Option+2 produces dead/special character `™` in `event.key`, but `code: "Digit2"` resolves cleanly.
  assert.equal(
    eventToShortcut({ altKey: true, ctrlKey: false, shiftKey: false, metaKey: false, key: "™", code: "Digit2" }),
    "Alt+2",
  );
  assert.equal(
    matchShortcutAction(
      { altKey: true, key: "™", code: "Digit2", target: { tagName: "DIV" } },
      DEFAULT_SHORTCUTS,
    ),
    "captureArea",
  );

  // Customized shortcut matches and overrides default.
  const customShortcuts = { ...DEFAULT_SHORTCUTS, captureArea: "Ctrl+Shift+X" };
  assert.equal(
    matchShortcutAction(
      { ctrlKey: true, shiftKey: true, key: "X", code: "KeyX", target: { tagName: "BODY" } },
      customShortcuts,
    ),
    "captureArea",
  );
  assert.equal(
    matchShortcutAction(
      { altKey: true, key: "2", code: "Digit2", target: { tagName: "BODY" } },
      customShortcuts,
    ),
    null,
  );

  // Never trigger inside editable inputs.
  assert.equal(
    matchShortcutAction(
      { altKey: true, key: "0", code: "Digit0", target: { tagName: "INPUT" } },
      DEFAULT_SHORTCUTS,
    ),
    null,
  );
  assert.equal(
    matchShortcutAction(
      { altKey: true, key: "0", code: "Digit0", target: { tagName: "DIV", isContentEditable: true } },
      DEFAULT_SHORTCUTS,
    ),
    null,
  );
});

test("orderFoldersForQuickDrop prioritizes default and recent unlocked folders", () => {
  const flat = flattenFolderTree([
    { id: "a", name: "Alpha", parent: null, itemCount: 1, isLocked: false },
    { id: "b", name: "Beta", parent: null, itemCount: 2, isLocked: false },
    { id: "c", name: "Gamma", parent: null, itemCount: 3, isLocked: false },
    { id: "v", name: "Vault", parent: null, itemCount: 0, isLocked: true },
  ]);
  const recent = recordRecentFolderId(["b", "a"], "c");
  assert.deepEqual(recent, ["c", "b", "a"]);

  const ordered = orderFoldersForQuickDrop(flat, recent, "b");
  assert.deepEqual(
    ordered.map((f) => f.id),
    ["b", "c", "a"],
  );
});

test("buildCreateFolderPayload validates and trims folder names", () => {
  assert.deepEqual(buildCreateFolderPayload({ folderName: "  UI   Refs  " }), {
    folderName: "UI Refs",
  });
  assert.deepEqual(buildCreateFolderPayload({ folderName: "Sub", parent: "fld-1" }), {
    folderName: "Sub",
    parent: "fld-1",
  });
  assert.throws(() => buildCreateFolderPayload({ folderName: "   " }));
});

test("buildDebugReport strictly redacts bearer tokens and Authorization headers", () => {
  const secret = "super-secret-mobile-token-98765";
  const logs = appendDiagnosticLog(
    [],
    {
      level: "error",
      event: "auth",
      detail: `Failed Authorization: Bearer ${secret} and raw ${secret}`,
      timestamp: "2026-12-26T00:00:00.000Z",
    },
    { token: secret },
  );

  const report = buildDebugReport({
    manifest: { name: "Suzaku Clipper", version: "0.2.0", manifest_version: 3 },
    settings: {
      ...DEFAULT_SETTINGS,
      connectionMode: "remote",
      serverUrl: "https://user:pass@studio.ts.net:8443/path?token=leak",
      token: secret,
    },
    connectionStatus: {
      connected: false,
      mode: "remote",
      serverUrl: "https://studio.ts.net:8443/ignored",
      lastError: `401 for Bearer ${secret}`,
    },
    logs,
    generatedAt: "2026-12-26T00:01:00.000Z",
  });

  const serialized = JSON.stringify(report);
  assert.equal(serialized.includes(secret), false, "secret token must never appear in debug report");
  assert.equal(serialized.includes("pass@"), false, "embedded URL password must be stripped");
  assert.equal(serialized.includes("token=leak"), false, "query params must be stripped");
  assert.equal("token" in report.settings, false, "token field must not exist in debug report");
  assert.equal(report.settings.hasBearerToken, true);
  assert.equal(report.settings.serverUrl, "https://studio.ts.net:8443");
  assert.equal(sanitizeServerUrlForDebug("http://127.0.0.1:47120/foo?bar=1"), "http://127.0.0.1:47120");
});

test("pickContentSettings excludes bearer token, serverUrl, and connectionMode from webpage content scripts", () => {
  const defaultContentSafe = pickContentSettings({});
  assert.equal(defaultContentSafe.altRightClickSave, true);

  const contentSafe = pickContentSettings({
    connectionMode: "remote",
    serverUrl: "https://private.ts.net:47120",
    token: "top-secret-bearer-token-never-in-tab",
    theme: "dark",
    dragMode: "bottom",
    altRightClickSave: false,
    askWhereToSave: true,
    downloadViaBrowser: true,
    screenshotFormat: "jpeg",
    retinaCapture: false,
    scrollDelaySec: 1.2,
    folderId: "fld-1",
    defaultTags: "art, ref",
  });

  assert.equal("token" in contentSafe, false, "token must never be exposed to content scripts");
  assert.equal("serverUrl" in contentSafe, false, "serverUrl must never be exposed to content scripts");
  assert.equal("connectionMode" in contentSafe, false);
  assert.equal(contentSafe.theme, "dark");
  assert.equal(contentSafe.dragMode, "bottom");
  assert.equal(contentSafe.altRightClickSave, false);
  assert.equal(contentSafe.askWhereToSave, true);
  assert.equal(contentSafe.downloadViaBrowser, true);
  assert.equal(contentSafe.screenshotFormat, "jpeg");
  assert.equal(contentSafe.retinaCapture, false);
  assert.equal(contentSafe.scrollDelaySec, 1.2);
  assert.equal(contentSafe.folderId, "fld-1");
  assert.equal(contentSafe.defaultTags, "art, ref");
});

test("sanitizeUrlForLog strips credentials, query strings, and fragments", () => {
  assert.equal(
    sanitizeUrlForLog("https://alice:pw@example.com/post/42?token=secret&page=2#comments"),
    "https://example.com/post/42",
  );
  assert.equal(sanitizeUrlForLog("chrome://extensions"), "(chrome:)");
  assert.equal(sanitizeUrlForLog(""), "(empty)");
});

test("sanitizeCaptureUrl strips credentials and enforces schemes", () => {
  assert.equal(
    sanitizeCaptureUrl("https://alice:s3cret@cdn.example.com/img/cat.png?w=800"),
    "https://cdn.example.com/img/cat.png?w=800",
  );
  assert.equal(
    sanitizeCaptureUrl("data:image/png;base64,iVBORw0KGgo="),
    "data:image/png;base64,iVBORw0KGgo=",
  );

  assert.throws(() => sanitizeCaptureUrl("data:image/png;base64,iVBORw0KGgo=", { allowDataUrl: false }));
  assert.throws(() => sanitizeCaptureUrl("data:text/plain,hello"));
  assert.throws(() => sanitizeCaptureUrl("data:image/png;base64,"));
  assert.throws(() => sanitizeCaptureUrl("blob:https://example.com/1234"));
  assert.throws(() => sanitizeCaptureUrl("file:///etc/passwd"));
  assert.throws(() => sanitizeCaptureUrl("javascript:alert(1)"));
  assert.throws(() => sanitizeCaptureUrl("chrome://extensions"));
  assert.throws(() => sanitizeCaptureUrl("https://example.com/a\r\nb"));
});

test("sanitizeReferer and sanitizeHeaders enforce phoenixd allowlist and strip unsafe values", () => {
  assert.equal(
    sanitizeReferer("https://user:pass@example.com/post/42?page=2#comments"),
    "https://example.com/post/42?page=2",
  );
  assert.equal(sanitizeReferer("chrome://settings"), null);
  assert.equal(sanitizeReferer("data:text/html,hi"), null);

  const cleaned = sanitizeHeaders({
    referer: "https://user:pass@example.com/gallery#top",
    "User-Agent": "Mozilla/5.0",
    Host: "evil.example",
    Authorization: "Bearer should-never-forward",
    "X-Custom": "ignored",
    Accept: "image/webp,*/*",
    Origin: "https://example.com\r\nX-Injected: 1",
  });

  assert.deepEqual(cleaned, {
    Referer: "https://example.com/gallery",
    "User-Agent": "Mozilla/5.0",
    Accept: "image/webp,*/*",
  });

  assert.equal(sanitizeHeaders({ Host: "evil.example" }), undefined);
  assert.equal(sanitizeHeaders({ Accept: "a".repeat(9000) }), undefined);
});

test("parseTagsInput trims and deduplicates tags case-insensitively", () => {
  assert.deepEqual(
    parseTagsInput("  Reference, lighting , reference, \n Character ,  "),
    ["Reference", "lighting", "Character"],
  );
  assert.deepEqual(parseTagsInput(["A", "a", "  B  ", ""]), ["A", "B"]);
});

test("inferItemName extracts clean names from explicit labels or URLs", () => {
  assert.equal(inferItemName("https://cdn.example.com/art/Sunset%20Sky.png?size=lg"), "Sunset Sky");
  assert.equal(inferItemName("https://cdn.example.com/art/photo.jpg", "  Hero\nShot  "), "Hero Shot");
  assert.equal(inferItemName("data:image/png;base64,abc"), "captured-media");
  assert.equal(inferItemName("https://example.com/"), "example.com");
});

test("buildAddFromUrlPayload constructs Eagle-compatible payload with Referer and defaults", () => {
  const payload = buildAddFromUrlPayload({
    url: "https://user:pw@cdn.example.com/media/clip.mp4",
    website: "https://user:pw@example.com/watch/9#t=10",
    tags: "video, Motion, video",
    folderId: "folder-abc",
  });

  assert.deepEqual(payload, {
    url: "https://cdn.example.com/media/clip.mp4",
    name: "clip",
    website: "https://example.com/watch/9#t=10",
    tags: ["video", "Motion"],
    folderId: "folder-abc",
    headers: {
      Referer: "https://example.com/watch/9",
    },
  });
});

test("buildAddBookmarkPayload enforces http(s) URLs and keeps optional thumbnail base64", () => {
  const payload = buildAddBookmarkPayload({
    url: "https://user:pw@example.com/article",
    name: "Design Reference",
    base64: "data:image/jpeg;base64,/9j/4AAQ",
    tags: ["bookmarks"],
    folderId: "fld-1",
  });

  assert.deepEqual(payload, {
    url: "https://example.com/article",
    name: "Design Reference",
    base64: "data:image/jpeg;base64,/9j/4AAQ",
    tags: ["bookmarks"],
    folderId: "fld-1",
  });

  assert.throws(() =>
    buildAddBookmarkPayload({
      url: "data:image/png;base64,iVBORw0KGgo=",
      name: "Not a bookmark",
    }),
  );
  assert.throws(() =>
    buildAddBookmarkPayload({
      url: "chrome://extensions",
      name: "Internal page",
    }),
  );
});

test("chunkBatchItems and buildAddFromUrlsPayload respect the 100-item daemon limit", () => {
  const items = Array.from({ length: 235 }, (_, idx) => ({
    url: `https://cdn.example.com/img-${idx}.png`,
    website: "https://example.com/gallery",
    folderId: "folder-1",
  }));

  const chunks = chunkBatchItems(items);
  assert.equal(chunks.length, 3);
  assert.equal(chunks[0].length, MAX_BATCH_SIZE);
  assert.equal(chunks[1].length, MAX_BATCH_SIZE);
  assert.equal(chunks[2].length, 35);

  const body = buildAddFromUrlsPayload(chunks[0], { folderId: "folder-1" });
  assert.equal(body.folderId, "folder-1");
  assert.equal(body.items.length, 100);
  assert.equal("folderId" in body.items[0], false);
  assert.equal(body.items[0].headers.Referer, "https://example.com/gallery");

  assert.throws(() => buildAddFromUrlsPayload([]));
  assert.throws(() => buildAddFromUrlsPayload(items.slice(0, 101)));
});

test("flattenFolderTree indents nested folders and stays safe on cycles", () => {
  const flat = flattenFolderTree([
    { id: "root", name: "Art", parent: null, itemCount: 5, isLocked: false },
    { id: "child", name: "Landscapes", parent: "root", itemCount: 2, isLocked: false },
    { id: "locked", name: "Private", parent: "root", itemCount: 0, isLocked: true },
    { id: "cycA", name: "Cycle A", parent: "cycB", itemCount: 0, isLocked: false },
    { id: "cycB", name: "Cycle B", parent: "cycA", itemCount: 0, isLocked: false },
  ]);

  assert.deepEqual(
    flat.map((f) => [f.id, f.depth, f.label, f.isLocked]),
    [
      ["root", 0, "Art", false],
      ["child", 1, "\u2014 Landscapes", false],
      ["locked", 1, "\u2014 Private (locked)", true],
      ["cycA", 0, "Cycle A", false],
      ["cycB", 1, "\u2014 Cycle B", false],
    ],
  );
});

test("resolveSelectedFolderId keeps unlocked folders and clears stale or locked ones", () => {
  const folders = flattenFolderTree([
    { id: "open-1", name: "Reference", parent: null, itemCount: 3, isLocked: false },
    { id: "vault-1", name: "Vault", parent: null, itemCount: 0, isLocked: true },
  ]);

  assert.deepEqual(resolveSelectedFolderId(folders, ""), {
    selectedFolderId: "",
    shouldClear: false,
  });
  assert.deepEqual(resolveSelectedFolderId(folders, "open-1"), {
    selectedFolderId: "open-1",
    shouldClear: false,
  });
  assert.deepEqual(resolveSelectedFolderId(folders, "vault-1"), {
    selectedFolderId: "",
    shouldClear: true,
  });
  assert.deepEqual(resolveSelectedFolderId(folders, "deleted-99"), {
    selectedFolderId: "",
    shouldClear: true,
  });
});

test("filterFoldersForPicker filters by query, lifts 40-item cap on matches, and preserves selected folder", () => {
  const many = Array.from({ length: 120 }, (_, i) => ({
    id: `f-${i}`,
    name: i < 80 ? `Concept ${i}` : `Other ${i}`,
    label: i < 80 ? `Concept ${i}` : `Other ${i}`,
    isLocked: i === 5,
  }));

  // Filtered query returns all 80 matches (well above the old 40-item cap).
  const filtered = filterFoldersForPicker(many, "concept", "");
  assert.equal(filtered.folders.length, 80);
  assert.equal(filtered.truncated, false);

  // Unfiltered list respects cap but still keeps an out-of-slice selected folder reachable.
  const capped = filterFoldersForPicker(many, "", "f-115", { maxUnfiltered: 20 });
  assert.equal(capped.truncated, true);
  assert.equal(capped.folders[0].id, "f-115");

  // includeLocked: false excludes locked folders.
  const unlockedOnly = filterFoldersForPicker(many, "concept", "", { includeLocked: false });
  assert.equal(unlockedOnly.folders.some((f) => f.id === "f-5"), false);
});

test("redactSecret removes bearer token occurrences and Authorization Bearer headers", () => {
  const token = "super-secret-bearer-token-999";
  assert.equal(
    redactSecret(`Failed with ${token} and Authorization: Bearer another-tok`, token),
    "Failed with [REDACTED] and Authorization: Bearer [REDACTED]",
  );
});
