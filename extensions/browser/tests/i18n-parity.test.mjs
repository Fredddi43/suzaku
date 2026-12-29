import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { SuzakuApiError, SuzakuClient } from "../lib/client.js";
import {
  SUPPORTED_I18N_LANGS,
  formatAccessCodeToggleLabel,
  formatConnectionStatus,
  getRawMessagesForLanguage,
  localizeErrorResponse,
  localizeServerUrlError,
  t,
} from "../lib/i18n.js";
import { normalizeServerUrl } from "../lib/suzaku-core.js";

const EXT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const REPO_ROOT = path.resolve(EXT_ROOT, "..", "..");

const FORBIDDEN_TOKEN_JARGON = [
  /bearer[\s-]*token/i,
  /rpc\.token/i,
  /ベアラートークン/,
  /访问令牌/,
];

function extractPlaceholders(str) {
  return [...String(str).matchAll(/\{(\w+)\}/g)].map((m) => m[1]).sort();
}

test("all supported locales share exact key parity, matching placeholders, and zero token jargon", () => {
  assert.deepEqual([...SUPPORTED_I18N_LANGS], ["en", "ja", "zh", "de"]);
  const enMessages = getRawMessagesForLanguage("en");
  const enKeys = Object.keys(enMessages).sort();
  assert.ok(enKeys.length > 0, "expected non-empty English dictionary");

  for (const lang of SUPPORTED_I18N_LANGS) {
    const dict = getRawMessagesForLanguage(lang);
    const keys = Object.keys(dict).sort();
    assert.deepEqual(keys, enKeys, `locale "${lang}" keys diverged from English`);

    for (const key of enKeys) {
      const value = dict[key];
      assert.equal(typeof value, "string", `missing value for "${key}" in "${lang}"`);
      assert.ok(value.trim().length > 0, `empty value for "${key}" in "${lang}"`);
      assert.deepEqual(
        extractPlaceholders(value),
        extractPlaceholders(enMessages[key]),
        `placeholder mismatch for "${key}" in "${lang}"`,
      );
      for (const pattern of FORBIDDEN_TOKEN_JARGON) {
        assert.equal(
          pattern.test(value),
          false,
          `forbidden token jargon (${pattern}) found in ${lang}["${key}"]: ${value}`,
        );
      }
    }
  }
});

test("access code terminology matches Desktop and Mobile canonical locales", () => {
  const expectedAccessCode = {
    en: "Access code",
    ja: "アクセスコード",
    zh: "访问码",
    de: "Zugangscode",
  };
  const coreLocaleFile = {
    en: "en.json",
    ja: "ja.json",
    zh: "zh-Hans.json",
    de: "de.json",
  };

  for (const lang of SUPPORTED_I18N_LANGS) {
    assert.equal(t(lang, "prefs.accessCode"), expectedAccessCode[lang]);
    assert.ok(
      t(lang, "status.remoteAccessCodeRequired").includes(expectedAccessCode[lang]) ||
        t(lang, "status.remoteAccessCodeRequired")
          .toLowerCase()
          .includes(expectedAccessCode[lang].toLowerCase()),
      `status.remoteAccessCodeRequired in "${lang}" should use canonical access code term`,
    );

    const corePath = path.join(REPO_ROOT, "crates", "phoenix-core", "locales", coreLocaleFile[lang]);
    if (fs.existsSync(corePath)) {
      const core = JSON.parse(fs.readFileSync(corePath, "utf8"));
      assert.equal(
        t(lang, "prefs.accessCode"),
        core["syncui.access_code"],
        `prefs.accessCode in "${lang}" must match phoenix-core syncui.access_code`,
      );
      assert.equal(
        t(lang, "status.remoteAccessCodeInvalid"),
        core["error.check_access_code"],
        `status.remoteAccessCodeInvalid in "${lang}" must match phoenix-core error.check_access_code`,
      );
      assert.equal(
        t(lang, "common.retry"),
        core["common.retry"],
        `common.retry in "${lang}" must match phoenix-core common.retry`,
      );
      assert.equal(
        t(lang, "common.refresh"),
        core["common.refresh"],
        `common.refresh in "${lang}" must match phoenix-core common.refresh`,
      );
    }
  }
});

test("popup.html binds all static elements to valid i18n keys and contains no token jargon", () => {
  const html = fs.readFileSync(path.join(EXT_ROOT, "popup.html"), "utf8");

  for (const pattern of FORBIDDEN_TOKEN_JARGON) {
    assert.equal(
      pattern.test(html),
      false,
      `popup.html must not contain forbidden token jargon (${pattern})`,
    );
  }

  // Every data-i18n* attribute in popup.html must exist across all supported locales.
  const attrRegex = /data-i18n(?:-(?:placeholder|title|aria-label))?="([^"]+)"/g;
  const referencedKeys = new Set();
  for (const match of html.matchAll(attrRegex)) {
    referencedKeys.add(match[1]);
  }
  assert.ok(referencedKeys.size >= 40, `expected >=40 data-i18n* keys in popup.html, got ${referencedKeys.size}`);

  for (const lang of SUPPORTED_I18N_LANGS) {
    const dict = getRawMessagesForLanguage(lang);
    for (const key of referencedKeys) {
      assert.equal(
        typeof dict[key],
        "string",
        `popup.html references "${key}" which is missing in locale "${lang}"`,
      );
    }
  }

  // Verify previously untranslated controls now declare data-i18n* attributes.
  const requiredBindings = [
    ['id="status-pill"', 'data-i18n-title="status.pillTitle"'],
    ['id="status-text"', 'data-i18n="status.checking"'],
    ['id="offline-banner-text"', 'data-i18n="status.localOffline"'],
    ['id="offline-retry-btn"', 'data-i18n="common.retry"'],
    ['class="action-menu"', 'data-i18n-aria-label="action.menuLabel"'],
    ['id="inline-drag-mode"', 'data-i18n-aria-label="prefs.dragMode"'],
    ['id="conn-local-status"', 'data-i18n="prefs.localDetecting"'],
    ['data-i18n="prefs.localHint"', "no access code required"],
    ['data-i18n="prefs.accessCode"', "Access code"],
    ['id="pref-access-code"', 'data-i18n-placeholder="prefs.accessCodePlaceholder"'],
    ['id="toggle-token-btn"', 'data-i18n="common.show"'],
    ['id="pref-new-folder-btn"', 'data-i18n="batch.newFolder"'],
    ['id="refresh-folders-btn"', 'data-i18n="common.refresh"'],
    ['id="pref-default-tags"', 'data-i18n-placeholder="prefs.defaultTagsPlaceholder"'],
  ];
  for (const [anchor, expected] of requiredBindings) {
    const idx = html.indexOf(anchor);
    assert.ok(idx >= 0, `expected popup.html to contain ${anchor}`);
    const snippet = html.slice(idx, idx + 320);
    assert.ok(
      snippet.includes(expected),
      `expected ${anchor} in popup.html to include ${expected}`,
    );
  }

  // Preferences default folder root option must also be localized.
  assert.match(
    html,
    /id="pref-folder-select"[\s\S]*?<option value="" data-i18n="batch\.folderRoot">/,
    "pref-folder-select root option must declare data-i18n=batch.folderRoot",
  );
});

test("popup.js routes dynamic status, feedback, and language switches through i18n", () => {
  const popupJs = fs.readFileSync(path.join(EXT_ROOT, "popup.js"), "utf8");

  // Ensure previously hardcoded English UI strings are gone from popup.js.
  const forbiddenHardcoded = [
    "Bearer token is required",
    "Probing http://127.0.0.1:47120",
    "Connected to ${libName}",
    "No active tab found.",
    "Bookmark is already in your Suzaku library.",
    "Failed to save bookmark.",
    "Screenshots work on http:// and https:// pages.",
    "Could not start capture on this page.",
    "Connected to remote Suzaku server.",
    "Could not connect to remote server.",
    "Could not generate debug report.",
    'showing ? "Show" : "Hide"',
    'setStatus("error", "Offline")',
  ];
  for (const snippet of forbiddenHardcoded) {
    assert.equal(
      popupJs.includes(snippet),
      false,
      `popup.js still contains hardcoded English snippet: ${snippet}`,
    );
  }

  // applyLanguage must refresh dynamic connection status, access code toggle, and active feedback.
  const applyLangMatch = popupJs.match(/function applyLanguage\([\s\S]*?\n\}/);
  assert.ok(applyLangMatch, "expected applyLanguage function in popup.js");
  assert.ok(applyLangMatch[0].includes("renderConnectionStatus()"));
  assert.ok(applyLangMatch[0].includes("renderAccessCodeVisibility()"));
  assert.ok(applyLangMatch[0].includes("renderActiveFeedback()"));
});

test("formatConnectionStatus localizes every connection state across all supported locales", () => {
  const states = [
    { kind: "checking", serverUrl: "http://127.0.0.1:47120" },
    {
      kind: "connected",
      mode: "local",
      serverUrl: "http://127.0.0.1:47120",
      libraryName: "Studio",
      totalItems: 42,
    },
    { kind: "error", mode: "local", code: "LOCAL_OFFLINE", params: null, hasToken: false },
    { kind: "error", mode: "local", code: "AUTH_REQUIRED", params: null, hasToken: false },
    { kind: "error", mode: "local", code: "HTTP_ERROR", params: null, hasToken: false },
    {
      kind: "error",
      mode: "remote",
      code: "AUTH_REQUIRED",
      params: { reason: "missing" },
      hasToken: false,
    },
    {
      kind: "error",
      mode: "remote",
      code: "AUTH_REQUIRED",
      params: { reason: "invalid" },
      hasToken: true,
    },
    {
      kind: "error",
      mode: "remote",
      code: "PERMISSION_REQUIRED",
      params: { origin: "https://nas.example/*" },
      hasToken: true,
    },
    { kind: "error", mode: "remote", code: "NETWORK_ERROR", params: null, hasToken: true },
    { kind: "error", mode: "remote", code: "FORBIDDEN", params: null, hasToken: true },
    { kind: "error", mode: "remote", code: "HTTP_ERROR", params: null, hasToken: true },
  ];

  for (const st of states) {
    const enView = formatConnectionStatus("en", st);
    for (const lang of SUPPORTED_I18N_LANGS) {
      const view = formatConnectionStatus(lang, st);
      assert.ok(view.pillText.length > 0);
      if (view.showBanner) {
        assert.ok(view.bannerText.length > 0);
      }
      if (lang !== "en" && st.kind === "error") {
        // Non-English error banners must never fall back to English text.
        assert.notEqual(
          view.bannerText,
          enView.bannerText,
          `locale "${lang}" banner matched English for ${JSON.stringify(st)}`,
        );
      }
    }
  }

  // Specific spot checks for localized remote errors and Show/Hide toggle.
  const jaAuthMissing = formatConnectionStatus("ja", {
    kind: "error",
    mode: "remote",
    code: "AUTH_REQUIRED",
    params: { reason: "missing" },
    hasToken: false,
  });
  assert.equal(jaAuthMissing.pillState, "warn");
  assert.equal(jaAuthMissing.pillText, "アクセスコードが必要です");
  assert.equal(jaAuthMissing.bannerText, "リモートサーバーにはアクセスコードが必要です。");

  const dePerm = formatConnectionStatus("de", {
    kind: "error",
    mode: "remote",
    code: "PERMISSION_REQUIRED",
    params: { origin: "https://nas.local/*" },
    hasToken: true,
  });
  assert.equal(dePerm.pillState, "warn");
  assert.equal(dePerm.bannerText, "Host-Berechtigung für https://nas.local/* erforderlich.");

  const zhOffline = formatConnectionStatus("zh", {
    kind: "error",
    mode: "remote",
    code: "NETWORK_ERROR",
    params: null,
    hasToken: true,
  });
  assert.equal(zhOffline.pillText, "离线");
  assert.equal(zhOffline.bannerText, "无法连接到远程服务器");

  // Remote HTTP errors (403/500) must not misreport the server as unreachable.
  const enRemoteForbidden = formatConnectionStatus("en", {
    kind: "error",
    mode: "remote",
    code: "FORBIDDEN",
    params: null,
    hasToken: true,
  });
  assert.equal(enRemoteForbidden.pillText, "Connection error");
  assert.equal(enRemoteForbidden.bannerText, "Action was rejected by Suzaku.");

  const enRemote500 = formatConnectionStatus("en", {
    kind: "error",
    mode: "remote",
    code: "HTTP_ERROR",
    params: null,
    hasToken: true,
  });
  assert.equal(enRemote500.pillText, "Connection error");
  assert.equal(enRemote500.bannerText, "Connection error");

  // Local 401 must not advise checking a remote access code.
  const enLocalAuth = formatConnectionStatus("en", {
    kind: "error",
    mode: "local",
    code: "AUTH_REQUIRED",
    params: null,
    hasToken: false,
  });
  assert.equal(enLocalAuth.pillState, "error");
  assert.equal(enLocalAuth.pillText, "Connection error");
  assert.equal(enLocalAuth.bannerText.toLowerCase().includes("access code"), false);

  assert.equal(formatAccessCodeToggleLabel("en", false), "Show");
  assert.equal(formatAccessCodeToggleLabel("en", true), "Hide");
  assert.equal(formatAccessCodeToggleLabel("ja", false), "表示");
  assert.equal(formatAccessCodeToggleLabel("ja", true), "隠す");
  assert.equal(formatAccessCodeToggleLabel("zh", false), "显示");
  assert.equal(formatAccessCodeToggleLabel("zh", true), "隐藏");
  assert.equal(formatAccessCodeToggleLabel("de", false), "Anzeigen");
  assert.equal(formatAccessCodeToggleLabel("de", true), "Ausblenden");
});

test("localizeErrorResponse and localizeServerUrlError map structured errors in every locale", () => {
  const errorCodes = [
    { code: "LOCAL_OFFLINE" },
    { code: "AUTH_REQUIRED", params: { reason: "missing" } },
    { code: "AUTH_REQUIRED", params: { reason: "invalid" } },
    { code: "PERMISSION_REQUIRED", params: { origin: "https://nas.example/*" } },
    { code: "NETWORK_ERROR" },
    { code: "READ_ONLY" },
    { code: "FORBIDDEN" },
    { code: "PAYLOAD_TOO_LARGE" },
    { code: "UNSUPPORTED_MEDIA" },
    { code: "FOLDER_NAME_REQUIRED" },
    { code: "NO_ACTIVE_TAB" },
    { code: "HTTP_ONLY" },
    { code: "UNKNOWN", error: "Raw English error that must not override localization" },
  ];

  for (const res of errorCodes) {
    const enMsg = localizeErrorResponse("en", res, "feedback.bookmarkSaveFailed");
    for (const lang of ["ja", "zh", "de"]) {
      const msg = localizeErrorResponse(lang, res, "feedback.bookmarkSaveFailed");
      assert.notEqual(msg, enMsg, `expected localized error for ${res.code} in ${lang}`);
      assert.equal(
        msg.includes("Raw English error"),
        false,
        `raw English error leaked into ${lang}`,
      );
    }
  }

  // Server URL validation errors from normalizeServerUrl carry structured codes.
  const urlCases = [
    ["", "prefs.serverUrlRequired"],
    ["not-a-url", "prefs.serverUrlInvalid"],
    ["http://user:pass@192.168.1.5:47120", "prefs.serverUrlNoCredentials"],
    ["http://192.168.1.5:47120/api", "prefs.serverUrlRootOnly"],
  ];
  for (const [input, expectedKey] of urlCases) {
    let caught = null;
    try {
      normalizeServerUrl(input);
    } catch (err) {
      caught = err;
    }
    assert.ok(caught, `expected normalizeServerUrl(${JSON.stringify(input)}) to throw`);
    for (const lang of SUPPORTED_I18N_LANGS) {
      assert.equal(localizeServerUrlError(lang, caught), t(lang, expectedKey));
    }
  }
});

test("SuzakuClient and background remote errors use access code wording and structured params", async () => {
  const client = new SuzakuClient({
    serverUrl: "https://studio.example.ts.net",
    token: "",
    fetchImpl: async () => {
      throw new Error("should not call fetch");
    },
  });

  await assert.rejects(
    () => client.getLibraryInfo(),
    (err) => {
      assert.ok(err instanceof SuzakuApiError);
      assert.equal(err.code, "AUTH_REQUIRED");
      assert.deepEqual(err.params, { reason: "missing" });
      for (const pattern of FORBIDDEN_TOKEN_JARGON) {
        assert.equal(pattern.test(err.message), false);
      }
      return true;
    },
  );

  const auth401Client = new SuzakuClient({
    serverUrl: "https://studio.example.ts.net",
    token: "wrong-code",
    fetchImpl: async () =>
      new Response(JSON.stringify({ error: "unauthorized" }), {
        status: 401,
        headers: { "Content-Type": "application/json" },
      }),
  });
  await assert.rejects(
    () => auth401Client.getLibraryInfo(),
    (err) =>
      err instanceof SuzakuApiError &&
      err.code === "AUTH_REQUIRED" &&
      err.params?.reason === "invalid",
  );
});
