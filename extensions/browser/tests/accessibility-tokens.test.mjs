import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

const EXT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

const SHARED_TOKEN_KEYS = [
  "--accent-fill",
  "--accent-fill-hover",
  "--accent-text",
  "--accent-soft",
  "--border-control",
  "--target-min",
];

function readExtFile(relPath) {
  return fs.readFileSync(path.join(EXT_ROOT, relPath), "utf8");
}

function stripCssComments(css) {
  return css.replace(/\/\*[\s\S]*?\*\//g, "");
}

/**
 * Extracts CSS rule blocks (`selector -> declaration body`) including rules nested inside
 * `@media (...) { ... }` blocks.
 */
function parseCssRules(rawCss) {
  const css = stripCssComments(rawCss);
  const rules = [];

  function walk(text, media = null) {
    let i = 0;
    while (i < text.length) {
      const openIdx = text.indexOf("{", i);
      if (openIdx === -1) break;
      const header = text.slice(i, openIdx).trim();
      let depth = 1;
      let j = openIdx + 1;
      while (j < text.length && depth > 0) {
        if (text[j] === "{") depth += 1;
        else if (text[j] === "}") depth -= 1;
        j += 1;
      }
      const body = text.slice(openIdx + 1, j - 1).trim();
      if (header.startsWith("@media")) {
        walk(body, header);
      } else if (!header.startsWith("@")) {
        const selectors = header
          .split(",")
          .map((s) => s.trim().replace(/\s+/g, " "))
          .filter(Boolean);
        rules.push({ media, selectors, body });
      }
      i = j;
    }
  }

  walk(css);
  return rules;
}

function parseDeclarations(body) {
  const map = {};
  for (const part of body.split(";")) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const colon = trimmed.indexOf(":");
    if (colon === -1) continue;
    const prop = trimmed.slice(0, colon).trim();
    const val = trimmed.slice(colon + 1).trim();
    map[prop] = val;
  }
  return map;
}

function findRuleDeclarations(rules, selector, mediaSubstring = null) {
  const merged = {};
  for (const rule of rules) {
    if (mediaSubstring === null && rule.media !== null) continue;
    if (mediaSubstring !== null && (!rule.media || !rule.media.includes(mediaSubstring))) continue;
    if (rule.selectors.includes(selector)) {
      Object.assign(merged, parseDeclarations(rule.body));
    }
  }
  return merged;
}

function extractShadowCss(contentJsSource) {
  const match = contentJsSource.match(/const\s+SHADOW_CSS\s*=\s*`([\s\S]*?)`;/);
  assert.ok(match, "Could not locate SHADOW_CSS template literal in content.js");
  return match[1];
}

function loadClassicThemeTokens() {
  const source = readExtFile("lib/theme-tokens.js");
  const sandbox = { globalThis: {} };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(source, sandbox, { filename: "lib/theme-tokens.js" });
  assert.ok(sandbox.SUZAKU_THEME_TOKENS, "lib/theme-tokens.js must attach globalThis.SUZAKU_THEME_TOKENS");
  return sandbox.SUZAKU_THEME_TOKENS;
}

function parseColor(value) {
  const trimmed = value.trim();
  if (trimmed.startsWith("#")) {
    let hex = trimmed.slice(1);
    if (hex.length === 3) {
      hex = hex
        .split("")
        .map((c) => c + c)
        .join("");
    }
    assert.equal(hex.length, 6, `Unsupported hex color: ${value}`);
    return {
      r: parseInt(hex.slice(0, 2), 16),
      g: parseInt(hex.slice(2, 4), 16),
      b: parseInt(hex.slice(4, 6), 16),
      a: 1,
    };
  }
  const rgbaMatch = trimmed.match(
    /^rgba?\(\s*(\d+(?:\.\d+)?)\s*,\s*(\d+(?:\.\d+)?)\s*,\s*(\d+(?:\.\d+)?)(?:\s*,\s*(\d+(?:\.\d+)?))?\s*\)$/,
  );
  assert.ok(rgbaMatch, `Unsupported color syntax: ${value}`);
  return {
    r: Number(rgbaMatch[1]),
    g: Number(rgbaMatch[2]),
    b: Number(rgbaMatch[3]),
    a: rgbaMatch[4] === undefined ? 1 : Number(rgbaMatch[4]),
  };
}

function compositeOver(fg, bg) {
  const a = fg.a;
  return {
    r: fg.r * a + bg.r * (1 - a),
    g: fg.g * a + bg.g * (1 - a),
    b: fg.b * a + bg.b * (1 - a),
    a: 1,
  };
}

function relativeLuminance({ r, g, b }) {
  const [rs, gs, bs] = [r, g, b].map((channel) => {
    const s = channel / 255;
    return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * rs + 0.7152 * gs + 0.0722 * bs;
}

function contrastRatio(colorA, colorB) {
  const la = relativeLuminance(colorA);
  const lb = relativeLuminance(colorB);
  return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05);
}

function parsePx(value, tokens) {
  let resolved = value.trim();
  const varMatch = resolved.match(/^var\((--[a-z0-9-]+)\)$/);
  if (varMatch) {
    resolved = tokens[varMatch[1]];
  }
  const pxMatch = String(resolved || "").match(/^(\d+(?:\.\d+)?)px$/);
  assert.ok(pxMatch, `Expected pixel length, got "${value}" (resolved "${resolved}")`);
  return Number(pxMatch[1]);
}

test("tokens.css and lib/theme-tokens.js maintain exact WCAG token parity across dark and light themes", () => {
  const tokensCssRules = parseCssRules(readExtFile("tokens.css"));
  const rootDark = findRuleDeclarations(tokensCssRules, ":root");
  const explicitDark = findRuleDeclarations(tokensCssRules, ':root[data-theme="dark"]');
  const explicitLight = findRuleDeclarations(tokensCssRules, ':root[data-theme="light"]');
  const mediaLight = findRuleDeclarations(
    tokensCssRules,
    ':root:not([data-theme="dark"])',
    "prefers-color-scheme: light",
  );

  const themeTokens = loadClassicThemeTokens();
  const shadowTokenRules = parseCssRules(themeTokens.shadowCss);
  const shadowDark = findRuleDeclarations(shadowTokenRules, ".sz-root");
  const shadowLight = findRuleDeclarations(shadowTokenRules, '.sz-root[data-theme="light"]');

  for (const key of SHARED_TOKEN_KEYS) {
    assert.ok(themeTokens.dark[key], `Missing dark token in lib/theme-tokens.js: ${key}`);
    assert.ok(themeTokens.light[key], `Missing light token in lib/theme-tokens.js: ${key}`);

    assert.equal(rootDark[key], themeTokens.dark[key], `:root ${key} diverged from lib/theme-tokens.js dark`);
    assert.equal(
      explicitDark[key],
      themeTokens.dark[key],
      `:root[data-theme="dark"] ${key} diverged from lib/theme-tokens.js dark`,
    );
    assert.equal(
      shadowDark[key],
      themeTokens.dark[key],
      `shadowCss .sz-root ${key} diverged from lib/theme-tokens.js dark`,
    );

    assert.equal(
      explicitLight[key],
      themeTokens.light[key],
      `:root[data-theme="light"] ${key} diverged from lib/theme-tokens.js light`,
    );
    assert.equal(
      mediaLight[key],
      themeTokens.light[key],
      `@media light ${key} diverged from lib/theme-tokens.js light`,
    );
    assert.equal(
      shadowLight[key],
      themeTokens.light[key],
      `shadowCss .sz-root[data-theme="light"] ${key} diverged from lib/theme-tokens.js light`,
    );
  }
});

test("popup.html loads tokens.css before popup.css and content.js injects shared tokens without legacy accent values", () => {
  const popupHtml = readExtFile("popup.html");
  const tokensLinkIdx = popupHtml.indexOf('<link rel="stylesheet" href="tokens.css"');
  const popupLinkIdx = popupHtml.indexOf('<link rel="stylesheet" href="popup.css"');
  assert.ok(tokensLinkIdx !== -1, "popup.html must link tokens.css");
  assert.ok(popupLinkIdx !== -1, "popup.html must link popup.css");
  assert.ok(tokensLinkIdx < popupLinkIdx, "tokens.css must be linked before popup.css in popup.html");

  const popupCss = readExtFile("popup.css");
  const contentJs = readExtFile("content.js");
  const shadowCss = extractShadowCss(contentJs);

  assert.match(
    contentJs,
    /SUZAKU_THEME_TOKENS\?\.shadowCss/,
    "content.js ensureShadowHost() must inject globalThis.SUZAKU_THEME_TOKENS.shadowCss",
  );

  for (const forbidden of ["#e05a3f", "#f06c51", "#d3482d", "var(--accent)", "var(--accent-hover)", "filter: brightness(1.08)"]) {
    assert.equal(
      popupCss.includes(forbidden),
      false,
      `popup.css must not contain legacy token or filter: ${forbidden}`,
    );
    assert.equal(
      shadowCss.includes(forbidden),
      false,
      `SHADOW_CSS in content.js must not contain legacy token or filter: ${forbidden}`,
    );
  }
});

test("WCAG 2.2 SC 1.4.3 text contrast (>= 4.5:1) and SC 1.4.11 UI border contrast (>= 3.0:1) pass in both themes", () => {
  const themeTokens = loadClassicThemeTokens();
  const popupRules = parseCssRules(readExtFile("popup.css"));
  const shadowRules = parseCssRules(extractShadowCss(readExtFile("content.js")));

  const popupDark = { ...findRuleDeclarations(popupRules, ":root"), ...themeTokens.dark };
  const popupLight = { ...findRuleDeclarations(popupRules, ':root[data-theme="light"]'), ...themeTokens.light };
  const shadowDark = { ...findRuleDeclarations(shadowRules, ".sz-root"), ...themeTokens.dark };
  const shadowLight = { ...findRuleDeclarations(shadowRules, '.sz-root[data-theme="light"]'), ...themeTokens.light };

  const white = parseColor("#ffffff");
  const darkPageBackdrop = parseColor("#15171d");
  const lightPageBackdrop = parseColor("#ffffff");

  const darkShadowSurface = compositeOver(parseColor(shadowDark["--surface"]), darkPageBackdrop);
  const darkShadowSurfaceAlt = compositeOver(parseColor(shadowDark["--surface-alt"]), darkPageBackdrop);
  const lightShadowSurface = compositeOver(parseColor(shadowLight["--surface"]), lightPageBackdrop);
  const lightShadowSurfaceAlt = compositeOver(parseColor(shadowLight["--surface-alt"]), lightPageBackdrop);

  const textPairs = [
    // Dark theme text contrast (SC 1.4.3 >= 4.5:1)
    ["dark: #ffffff on --accent-fill", white, parseColor(popupDark["--accent-fill"])],
    ["dark: #ffffff on --accent-fill-hover", white, parseColor(popupDark["--accent-fill-hover"])],
    ["dark: --accent-text on popup --bg", parseColor(popupDark["--accent-text"]), parseColor(popupDark["--bg"])],
    ["dark: --accent-text on popup --surface", parseColor(popupDark["--accent-text"]), parseColor(popupDark["--surface"])],
    ["dark: --accent-text on popup --surface-alt", parseColor(popupDark["--accent-text"]), parseColor(popupDark["--surface-alt"])],
    ["dark: --accent-text on shadow --surface", parseColor(shadowDark["--accent-text"]), darkShadowSurface],
    [
      "dark: --accent-text on #offline-banner",
      parseColor(popupDark["--accent-text"]),
      compositeOver(parseColor(popupDark["--accent-soft"]), parseColor(popupDark["--bg"])),
    ],
    [
      "dark: --accent-text on .shortcut-btn.recording",
      parseColor(popupDark["--accent-text"]),
      compositeOver(parseColor(popupDark["--accent-soft"]), parseColor(popupDark["--surface"])),
    ],
    ["dark: --text-muted on popup --surface-alt", parseColor(popupDark["--text-muted"]), parseColor(popupDark["--surface-alt"])],
    ["dark: --muted on shadow --surface-alt", parseColor(shadowDark["--muted"]), darkShadowSurfaceAlt],

    // Light theme text contrast (SC 1.4.3 >= 4.5:1)
    ["light: #ffffff on --accent-fill", white, parseColor(popupLight["--accent-fill"])],
    ["light: #ffffff on --accent-fill-hover", white, parseColor(popupLight["--accent-fill-hover"])],
    ["light: --accent-text on popup --bg", parseColor(popupLight["--accent-text"]), parseColor(popupLight["--bg"])],
    ["light: --accent-text on popup --surface", parseColor(popupLight["--accent-text"]), parseColor(popupLight["--surface"])],
    ["light: --accent-text on popup --surface-alt", parseColor(popupLight["--accent-text"]), parseColor(popupLight["--surface-alt"])],
    ["light: --accent-text on shadow --surface", parseColor(shadowLight["--accent-text"]), lightShadowSurface],
    [
      "light: --accent-text on #offline-banner",
      parseColor(popupLight["--accent-text"]),
      compositeOver(parseColor(popupLight["--accent-soft"]), parseColor(popupLight["--bg"])),
    ],
    [
      "light: --accent-text on .shortcut-btn.recording",
      parseColor(popupLight["--accent-text"]),
      compositeOver(parseColor(popupLight["--accent-soft"]), parseColor(popupLight["--surface"])),
    ],
    ["light: --text-muted on popup --surface-alt", parseColor(popupLight["--text-muted"]), parseColor(popupLight["--surface-alt"])],
    ["light: --muted on shadow --surface-alt", parseColor(shadowLight["--muted"]), lightShadowSurfaceAlt],
  ];

  for (const [label, fg, bg] of textPairs) {
    const ratio = contrastRatio(fg, bg);
    assert.ok(
      ratio >= 4.5,
      `WCAG 1.4.3 failure for ${label}: expected >= 4.50:1, got ${ratio.toFixed(2)}:1`,
    );
  }

  const borderPairs = [
    // Dark theme UI boundary contrast (SC 1.4.11 >= 3.0:1)
    ["dark: --border-control vs popup --bg", parseColor(popupDark["--border-control"]), parseColor(popupDark["--bg"])],
    ["dark: --border-control vs popup --surface", parseColor(popupDark["--border-control"]), parseColor(popupDark["--surface"])],
    ["dark: --border-control vs popup --surface-alt", parseColor(popupDark["--border-control"]), parseColor(popupDark["--surface-alt"])],
    ["dark: --border-control vs shadow --surface", parseColor(shadowDark["--border-control"]), darkShadowSurface],
    ["dark: --border-control vs shadow --surface-alt", parseColor(shadowDark["--border-control"]), darkShadowSurfaceAlt],

    // Light theme UI boundary contrast (SC 1.4.11 >= 3.0:1)
    ["light: --border-control vs popup --surface", parseColor(popupLight["--border-control"]), parseColor(popupLight["--surface"])],
    ["light: --border-control vs popup --bg", parseColor(popupLight["--border-control"]), parseColor(popupLight["--bg"])],
    ["light: --border-control vs popup --surface-alt", parseColor(popupLight["--border-control"]), parseColor(popupLight["--surface-alt"])],
    ["light: --border-control vs shadow --surface", parseColor(shadowLight["--border-control"]), lightShadowSurface],
    ["light: --border-control vs shadow --surface-alt", parseColor(shadowLight["--border-control"]), lightShadowSurfaceAlt],
  ];

  for (const [label, borderColor, surfaceColor] of borderPairs) {
    const ratio = contrastRatio(borderColor, surfaceColor);
    assert.ok(
      ratio >= 3.0,
      `WCAG 1.4.11 failure for ${label}: expected >= 3.00:1, got ${ratio.toFixed(2)}:1`,
    );
  }
});

test("all active UI component boundaries use --border-control and pointer targets meet 24x24px (SC 2.5.8)", () => {
  const themeTokens = loadClassicThemeTokens();
  const popupRules = parseCssRules(readExtFile("popup.css"));
  const shadowRules = parseCssRules(extractShadowCss(readExtFile("content.js")));

  const popupBorderSelectors = [
    ".input-field",
    ".delay-input",
    ".inline-select",
    ".compact-select",
    ".btn-secondary",
    ".btn-ghost",
    ".shortcut-btn",
    ".switch",
    ".segmented",
    ".chip",
    ".media-card",
  ];
  for (const selector of popupBorderSelectors) {
    const decls = findRuleDeclarations(popupRules, selector);
    assert.match(
      decls.border || "",
      /var\(--border-control\)/,
      `popup.css ${selector} must use var(--border-control) for its border`,
    );
  }

  const shadowBorderSelectors = [
    ".sz-input",
    ".sz-textarea",
    ".sz-btn",
    ".sz-chip",
    ".sz-batch-card",
  ];
  for (const selector of shadowBorderSelectors) {
    const decls = findRuleDeclarations(shadowRules, selector);
    assert.match(
      decls.border || "",
      /var\(--border-control\)/,
      `SHADOW_CSS ${selector} must use var(--border-control) for its border`,
    );
  }

  // Verify SC 2.5.8 Technique C42 target sizes >= 24px
  assert.ok(
    parsePx(themeTokens.dark["--target-min"], themeTokens.dark) >= 24,
    "--target-min must be at least 24px",
  );

  const popupTargetSelectors = [".btn-link", ".chip", ".switch"];
  for (const selector of popupTargetSelectors) {
    const decls = findRuleDeclarations(popupRules, selector);
    assert.ok(decls["min-width"], `popup.css ${selector} must define min-width`);
    assert.ok(decls["min-height"], `popup.css ${selector} must define min-height`);
    assert.ok(
      parsePx(decls["min-width"], themeTokens.dark) >= 24,
      `popup.css ${selector} min-width must be >= 24px`,
    );
    assert.ok(
      parsePx(decls["min-height"], themeTokens.dark) >= 24,
      `popup.css ${selector} min-height must be >= 24px`,
    );
  }

  const shadowTargetSelectors = [".sz-btn-icon", ".sz-chip"];
  for (const selector of shadowTargetSelectors) {
    const decls = findRuleDeclarations(shadowRules, selector);
    assert.ok(decls["min-width"], `SHADOW_CSS ${selector} must define min-width`);
    assert.ok(decls["min-height"], `SHADOW_CSS ${selector} must define min-height`);
    assert.ok(
      parsePx(decls["min-width"], themeTokens.dark) >= 24,
      `SHADOW_CSS ${selector} min-width must be >= 24px`,
    );
    assert.ok(
      parsePx(decls["min-height"], themeTokens.dark) >= 24,
      `SHADOW_CSS ${selector} min-height must be >= 24px`,
    );
  }

  // Verify inline-flex centering on compact buttons/chips and >= 4px gap for adjacent Batch Save controls
  for (const [rules, selector] of [
    [popupRules, ".btn-link"],
    [popupRules, ".chip"],
    [shadowRules, ".sz-btn-icon"],
    [shadowRules, ".sz-chip"],
  ]) {
    const decls = findRuleDeclarations(rules, selector);
    assert.equal(decls.display, "inline-flex", `${selector} must use display: inline-flex`);
    assert.equal(decls["align-items"], "center", `${selector} must center items vertically`);
    assert.equal(decls["justify-content"], "center", `${selector} must center items horizontally`);
  }

  const batchRight = findRuleDeclarations(popupRules, ".batch-right-controls");
  assert.ok(
    parsePx(batchRight.gap || "0px", themeTokens.dark) >= 4,
    ".batch-right-controls must maintain at least 4px gap between adjacent controls",
  );
});
