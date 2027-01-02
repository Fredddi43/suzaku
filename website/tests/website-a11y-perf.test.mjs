import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import {
  createHeroMotionController,
  wireMobileNavDrawer,
} from '../src/landing.mjs';
import { phoenixLayout } from '../src/phoenix.mjs';
import {
  applyPageTheme,
  formatStarCount,
  initGitHubStars,
} from '../src/site-chrome.mjs';
import {
  ALLOWED_CAPABILITIES,
  ALLOWED_CATEGORIES,
  ALLOWED_PERMISSIONS,
  MAX_URL_LENGTH,
  escapeHtml,
  isSafeHttpsUrl,
  isSafeLocalFeedUrl,
  isValidGitHubRepo,
  isValidRepoSlug,
} from '../src/plugin-validation.mjs';
import {
  loadCatalog,
  renderPluginCardHtml,
} from '../src/plugins-directory.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const WEBSITE_DIR = path.resolve(__dirname, '..');
const read = (file) => fs.readFileSync(path.join(WEBSITE_DIR, file), 'utf8');
const PAGES = ['index.html', 'plugins.html', 'privacy.html'];
const REPO_ROOT = path.resolve(WEBSITE_DIR, '..');

/* ==========================================================================
   WCAG 2.1 Color Contrast Helpers
   ========================================================================== */

function parseCssColor(raw) {
  const s = raw.trim();
  const hex = s.match(/^#([0-9a-f]{6})$/i);
  if (hex) {
    const n = parseInt(hex[1], 16);
    return { r: (n >> 16) & 255, g: (n >> 8) & 255, b: n & 255 };
  }
  throw new Error(`Unsupported CSS color format in test: ${raw}`);
}

function relativeLuminance({ r, g, b }) {
  const lin = [r, g, b].map((c) => {
    const v = c / 255;
    return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
  });
  return 0.2126 * lin[0] + 0.7152 * lin[1] + 0.0722 * lin[2];
}

function contrastRatio(colorA, colorB) {
  const l1 = relativeLuminance(colorA);
  const l2 = relativeLuminance(colorB);
  const [hi, lo] = l1 >= l2 ? [l1, l2] : [l2, l1];
  return (hi + 0.05) / (lo + 0.05);
}

function extractCssVars(cssText, blockSelectorRegex) {
  const match = cssText.match(blockSelectorRegex);
  assert.ok(match, `Could not locate CSS block matching ${blockSelectorRegex}`);
  const vars = {};
  for (const [, name, value] of match[1].matchAll(/(--[a-z0-9-]+)\s*:\s*([^;]+);/gi)) {
    vars[name] = value.trim();
  }
  return vars;
}

test('text, links and the vermilion field meet WCAG AA contrast in both themes', () => {
  const css = read('styles.css');
  const dark = extractCssVars(css, /:root\s*\{([\s\S]*?)\n\}/);
  const light = { ...dark, ...extractCssVars(css, /html\[data-page-theme='light'\]\s*\{([\s\S]*?)\n\}/) };
  for (const [theme, vars] of [['dark', dark], ['light', light]]) {
    for (const [text, surface] of [
      ...['--ink', '--ink-2', '--ink-3', '--link'].flatMap((ink) => [[ink, '--page'], [ink, '--elev']]),
      ['--on-vermilion', '--vermilion'],
    ]) {
      const ratio = contrastRatio(parseCssColor(vars[text]), parseCssColor(vars[surface]));
      assert.ok(ratio >= 4.5, `${theme} ${text} on ${surface} is ${ratio.toFixed(2)}:1`);
    }
  }
  // White on vermilion is only 3.5:1, so the field and the main button keep black text.
  assert.match(css, /\.field \{ background: var\(--vermilion\); color: #000000; \}/);
  assert.match(css, /\.btn-primary \{ background: var\(--vermilion\); color: var\(--on-vermilion\); \}/);
  assert.match(css, /a \{ color: inherit; text-underline-offset/);
});

test('skip links, hero motion pause toggle, and dynamic prefers-reduced-motion listener work', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');

  for (const [name, html] of [
    ['index.html', indexHtml],
    ['plugins.html', pluginsHtml],
  ]) {
    assert.ok(
      html.includes('<a class="skip-link" href="#main-content">Skip to main content</a>'),
      `${name} missing skip-to-content link`,
    );
    assert.ok(
      html.includes('<main id="main-content" tabindex="-1">'),
      `${name} missing <main id="main-content" tabindex="-1"> target`,
    );
  }
  assert.ok(indexHtml.includes('id="hero-motion-toggle"'), 'index.html missing hero animation pause button');
  assert.ok(pluginsHtml.includes('id="shortcuts-toggle"'), 'plugins.html missing shortcut toggle button');

  // Test createHeroMotionController with mocked matchMedia & rAF
  const listeners = new Map();
  let mqMatches = false;
  const mockMq = {
    get matches() {
      return mqMatches;
    },
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    removeEventListener(type) {
      listeners.delete(type);
    },
  };

  let rafCount = 0;
  let cancelledId = null;
  let drawCalls = 0;
  const attrs = {};
  const labelEl = { textContent: '' };
  let clickHandler = null;
  const mockBtn = {
    setAttribute(k, v) {
      attrs[k] = v;
    },
    querySelector: () => labelEl,
    addEventListener(type, fn) {
      if (type === 'click') clickHandler = fn;
    },
  };

  const ctrl = createHeroMotionController({
    toggleBtn: mockBtn,
    matchMediaImpl: () => mockMq,
    requestFrame: () => ++rafCount,
    cancelFrame: (id) => {
      cancelledId = id;
    },
    onDraw: () => {
      drawCalls += 1;
    },
    doc: { hidden: false, addEventListener() {} },
  });

  // Starts playing when reduced motion is false
  assert.equal(ctrl.isPaused(), false);
  assert.equal(attrs['aria-pressed'], 'false');
  assert.equal(labelEl.textContent, 'Pause animation');
  assert.equal(rafCount, 1);

  // User clicks Pause button -> stable label "Pause animation" with aria-pressed="true" (no double inversion)
  clickHandler();
  assert.equal(ctrl.isPaused(), true);
  assert.equal(attrs['aria-pressed'], 'true');
  assert.equal(attrs['aria-label'], undefined);
  assert.equal(labelEl.textContent, 'Pause animation');
  assert.equal(cancelledId, 1);

  // User clicks Pause button again -> resumes, aria-pressed="false"
  clickHandler();
  assert.equal(ctrl.isPaused(), false);
  assert.equal(attrs['aria-pressed'], 'false');
  assert.equal(labelEl.textContent, 'Pause animation');
  assert.equal(rafCount, 2);

  // OS dynamically enables prefers-reduced-motion: reduce
  mqMatches = true;
  const changeFn = listeners.get('change');
  assert.equal(typeof changeFn, 'function', 'must attach matchMedia change listener');
  changeFn({ matches: true });
  assert.equal(ctrl.isPaused(), true);
  assert.equal(attrs['aria-pressed'], 'true');
  assert.equal(cancelledId, 2);

  // OS turns prefers-reduced-motion off -> resumes cleanly
  mqMatches = false;
  changeFn({ matches: false });
  assert.equal(ctrl.isPaused(), false);
  assert.equal(rafCount, 3);
  assert.ok(drawCalls >= 1);
  ctrl.destroy();
});

test('mobile navigation drawer and keyboard-focusable template <pre> are wired', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');

  for (const [name, html] of [
    ['index.html', indexHtml],
    ['plugins.html', pluginsHtml],
  ]) {
    assert.ok(html.includes('id="mobile-nav-toggle"'), `${name} missing mobile nav toggle button`);
    assert.ok(html.includes('id="mobile-nav-drawer"'), `${name} missing mobile nav drawer`);
  }

  // Test wireMobileNavDrawer open, Escape close + focus restore, link click close
  let toggleFocused = false;
  const btnAttrs = {};
  const btnListeners = {};
  const drawerListeners = {};
  const docListeners = {};
  const toggleBtn = {
    setAttribute(k, v) {
      btnAttrs[k] = v;
    },
    addEventListener(t, fn) {
      btnListeners[t] = fn;
    },
    focus() {
      toggleFocused = true;
    },
    contains: () => false,
  };
  const drawerEl = {
    hidden: true,
    addEventListener(t, fn) {
      drawerListeners[t] = fn;
    },
    contains: () => false,
  };
  const mockDoc = {
    addEventListener(t, fn) {
      docListeners[t] = fn;
    },
  };

  const nav = wireMobileNavDrawer({ toggleBtn, drawerEl, doc: mockDoc });
  assert.equal(nav.isOpen(), false);
  btnListeners.click();
  assert.equal(nav.isOpen(), true);
  assert.equal(drawerEl.hidden, false);
  assert.equal(btnAttrs['aria-expanded'], 'true');

  // Escape closes and restores focus to toggle button
  docListeners.keydown({ key: 'Escape' });
  assert.equal(nav.isOpen(), false);
  assert.equal(drawerEl.hidden, true);
  assert.equal(btnAttrs['aria-expanded'], 'false');
  assert.equal(toggleFocused, true);

  // Plugin submission template <pre> must be keyboard-focusable
  assert.ok(
    /<pre\b[^>]*class="template-pre"[^>]*tabindex="0"[^>]*aria-label="[^"]+"/.test(pluginsHtml),
    'plugins.html template <pre> must have tabindex="0" and descriptive aria-label',
  );
});

test('plugin directory cards avoid nested interactive elements, fix heading hierarchy, and use status live region', () => {
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');
  const pluginsJs = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.mjs'), 'utf8');

  // Heading hierarchy: h2 before h3 cards
  assert.ok(pluginsHtml.includes('<h2 id="directory-heading"'), 'plugins.html must have <h2> before <h3> plugin cards');

  // Grid must NOT have aria-live; dedicated status region must exist
  assert.equal(/id="plugin-grid"[^>]*aria-live/.test(pluginsHtml), false, '#plugin-grid must not have aria-live');
  assert.ok(
    pluginsHtml.includes('id="directory-status"') &&
      pluginsHtml.includes('role="status" aria-live="polite"'),
    'plugins.html must have dedicated role="status" aria-live="polite" region',
  );

  // Card markup verification
  const html = renderPluginCardHtml({
    id: 'test-plugin',
    name: 'Test Plugin',
    version: '1.0.0',
    description: 'Description',
    author: 'Tester',
    repo: 'Fredddi43/suzaku-plugins',
    category: 'Workflow',
    capabilities: ['ToolbarAction'],
    permissions: ['library:read'],
    stars: 5,
    updatedAt: '2026-12-23T00:00:00Z',
    verified: true,
    starterTemplate: false,
  });

  assert.equal(html.includes('role="button"'), false, 'plugin card <article> must not use role="button"');
  assert.ok(html.includes('<h3 class="plugin-title">'), 'card must use <h3> title');
  assert.ok(html.includes('class="plugin-title-btn"'), 'card must expose a button for the details');
  assert.ok(html.includes('<ul class="plugin-perms" aria-label="Permissions">'), 'permissions must be a list');
  assert.ok(html.includes('Workflow, verified'));
  assert.ok(html.includes('5 GitHub stars'));
  assert.ok(html.indexOf('data-stop-card="1"') > html.indexOf('</button>'), 'the repository link must be a sibling of the button');

  // Category pills updated in place (no innerHTML replacement inside updateCategoryPills)
  assert.ok(pluginsJs.includes('function updateCategoryPills()'), 'category pills must be updated in place');
  const updateFn = pluginsJs.match(/function updateCategoryPills\(\)\s*\{[\s\S]*?\n  \}/)?.[0] ?? '';
  assert.equal(updateFn.includes('.innerHTML'), false, 'updateCategoryPills must not rebuild DOM via innerHTML');
});

test('generic elements never carry an aria-label without a role', () => {
  for (const file of [...PAGES, 'src/plugins-directory.mjs']) {
    const bare = [...read(file).matchAll(/<(?:div|span)\b(?![^>]*\brole=)[^>]*\baria-label=/g)];
    assert.deepEqual(bare.map((m) => m[0]), [], file);
  }
});

test('plugin directory loadCatalog boots immediately from inline JSON with zero duplicate fetch', async () => {
  let fetchCalls = 0;
  const mockFetch = async () => {
    fetchCalls += 1;
    return {
      ok: true,
      json: async () => ({
        version: 1,
        plugins: [{ id: 'from-network', name: 'Network Plugin', category: 'Workflow' }],
      }),
    };
  };

  // Inline payload present -> zero network fetch
  const docWithInline = {
    getElementById: (id) =>
      id === 'plugins-source-fallback'
        ? {
            textContent: JSON.stringify({
              version: 1,
              plugins: [{ id: 'from-inline', name: 'Inline Plugin', category: 'Workflow' }],
            }),
          }
        : null,
  };
  const inlineResult = await loadCatalog({
    doc: docWithInline,
    fetchImpl: mockFetch,
    protocol: 'https:',
  });
  assert.equal(fetchCalls, 0, 'must not fetch plugins-source.json when inline catalog is present');
  assert.equal(inlineResult.plugins.length, 1);
  assert.equal(inlineResult.plugins[0].id, 'from-inline');

  // Inline payload missing -> gracefully falls back to fetch
  const docWithoutInline = { getElementById: () => null };
  const netResult = await loadCatalog({
    doc: docWithoutInline,
    fetchImpl: mockFetch,
    protocol: 'https:',
  });
  assert.equal(fetchCalls, 1, 'should fetch plugins-source.json only when inline catalog is missing');
  assert.equal(netResult.plugins[0].id, 'from-network');
});

test('shared plugin-validation.mjs is imported by both registry script and website with 512-char URL cap', () => {
  const registryScript = fs.readFileSync(
    path.join(REPO_ROOT, 'scripts/build_plugin_registry.mjs'),
    'utf8',
  );
  const pluginsJs = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.mjs'), 'utf8');

  assert.ok(
    registryScript.includes("from '../website/src/plugin-validation.mjs'"),
    'build_plugin_registry.mjs must import from website/src/plugin-validation.mjs',
  );
  assert.ok(
    pluginsJs.includes("from './plugin-validation.mjs'"),
    'plugins-directory.mjs must import from ./plugin-validation.mjs',
  );

  // Zero duplicated implementations
  assert.equal(pluginsJs.includes('function isSafeHttpsUrl'), false);
  assert.equal(pluginsJs.includes('function isValidRepoSlug'), false);
  assert.equal(pluginsJs.includes('function escapeHtml'), false);
  assert.equal(registryScript.includes('function isSafeHttpsUrl'), false);
  assert.equal(registryScript.includes('function isValidGitHubRepo'), false);

  // Consistent 512-character max URL length enforcement
  assert.equal(MAX_URL_LENGTH, 512);
  const urlAtLimit = `https://example.com/${'a'.repeat(512 - 'https://example.com/'.length)}`;
  const urlOverLimit = `${urlAtLimit}x`;
  assert.equal(isSafeHttpsUrl(urlAtLimit), true);
  assert.equal(isSafeHttpsUrl(urlOverLimit), false);
  assert.equal(isSafeLocalFeedUrl(urlOverLimit), false);

  // Shared repo slug & HTML escaping & allowlists
  assert.equal(isValidRepoSlug, isValidGitHubRepo);
  assert.equal(isValidRepoSlug('Fredddi43/suzaku'), true);
  assert.equal(isValidRepoSlug('../escape'), false);
  assert.equal(escapeHtml('<script>"&\''), '&lt;script&gt;&quot;&amp;&#39;');
  assert.ok(ALLOWED_CATEGORIES.length >= 5);
  assert.ok(ALLOWED_CAPABILITIES.length >= 8);
  assert.ok(ALLOWED_PERMISSIONS.length >= 10);
});

test('toggle buttons satisfy WCAG 2.5.3 Label-in-Name with non-inverted aria-pressed semantics', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');
  const pluginsJs = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.mjs'), 'utf8');
  const landingJs = fs.readFileSync(path.join(WEBSITE_DIR, 'src/landing.mjs'), 'utf8');

  // Hero animation toggle: stable "Pause animation" label with aria-pressed, no mismatched aria-label
  const heroBtn = indexHtml.match(/<button\b[^>]*id="hero-motion-toggle"[\s\S]*?<\/button>/)?.[0] ?? '';
  assert.ok(heroBtn.includes('Pause animation'), 'hero motion toggle must display stable "Pause animation"');
  assert.equal(heroBtn.includes('aria-label='), false, 'hero motion toggle must not override visible text with mismatched aria-label');
  assert.equal(landingJs.includes('Resume background animation'), false, 'landing.mjs must not invert aria-label + aria-pressed');

  // Plugin directory shortcut toggle: stable "Single-key shortcuts" label with aria-pressed, no overriding aria-label
  const dirBtn = pluginsHtml.match(/<button\b[^>]*id="shortcuts-toggle"[\s\S]*?<\/button>/)?.[0] ?? '';
  assert.ok(dirBtn.includes('Single-key shortcuts'));
  assert.equal(dirBtn.includes('aria-label='), false, 'directory shortcut toggle must not override visible text');
  assert.equal(pluginsJs.includes("'Shortcuts: Off'"), false, 'directory shortcut toggle must keep stable label with aria-pressed');

});

test('nav.hero-platforms links satisfy WCAG 2.5.3 Label-in-Name', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const heroPlatforms = indexHtml.match(/<nav\b[^>]*class="hero-platforms"[^>]*>([\s\S]*?)<\/nav>/)?.[1] ?? '';
  const anchors = [...heroPlatforms.matchAll(/<a\b([^>]*)>([\s\S]*?)<\/a>/g)];
  assert.equal(anchors.length, 7, 'nav.hero-platforms should contain 7 platform links');

  const HTML_ENTITIES = { amp: '&', lt: '<', gt: '>', quot: '"', '#39': "'", nbsp: ' ' };
  const normalize = (text) =>
    text
      .replace(/&(amp|lt|gt|quot|#39|nbsp);/g, (_, name) => HTML_ENTITIES[name])
      .replace(/[^\p{L}\p{N}\s]+/gu, ' ')
      .replace(/\s+/g, ' ')
      .trim()
      .toLowerCase();

  const extractVisibleText = (html) => {
    let text = '';
    let i = 0;
    let svgDepth = 0;
    while (i < html.length) {
      if (html[i] === '<') {
        const closeIdx = html.indexOf('>', i + 1);
        if (closeIdx === -1) break;
        const tag = html.slice(i + 1, closeIdx).trim().toLowerCase();
        if (tag.startsWith('svg') && (tag.length === 3 || /[\s/>]/.test(tag[3])) && !tag.endsWith('/')) {
          svgDepth += 1;
        } else if (tag === '/svg' && svgDepth > 0) {
          svgDepth -= 1;
        }
        i = closeIdx + 1;
        continue;
      }
      if (svgDepth === 0) {
        text += html[i];
      }
      i += 1;
    }
    return text;
  };

  for (const [, attrs, innerHtml] of anchors) {
    const ariaLabel = attrs.match(/\baria-label="([^"]*)"/)?.[1];
    const visibleText = normalize(extractVisibleText(innerHtml));
    const imgAlt = innerHtml.match(/<img\b[^>]*\balt="([^"]*)"/)?.[1];
    const labelSource = visibleText || (imgAlt !== undefined ? normalize(imgAlt) : '');
    assert.ok(labelSource.length > 0, `hero-platforms link must have visible text or non-empty img alt: ${innerHtml}`);
    if (ariaLabel !== undefined) {
      const accessibleName = normalize(ariaLabel);
      assert.ok(
        accessibleName.includes(labelSource),
        `WCAG 2.5.3 Label-in-Name violation: aria-label "${ariaLabel}" must contain visible label "${labelSource}"`,
      );
    }
  }
});

test('all 8 install and store badge links in index.html satisfy WCAG 2.5.3 Label-in-Name', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const HTML_ENTITIES = { amp: '&', lt: '<', gt: '>', quot: '"', '#39': "'", nbsp: ' ' };
  const decodeEntities = (text) =>
    text.replace(/&(amp|lt|gt|quot|#39|nbsp);/g, (_, name) => HTML_ENTITIES[name]);
  const normalize = (text) =>
    decodeEntities(text)
      .replace(/[^\p{L}\p{N}\s]+/gu, ' ')
      .replace(/\s+/g, ' ')
      .trim()
      .toLowerCase();

  // Path-based SVGs and raster PNGs whose visible text cannot be read from <text> nodes
  const GRAPHIC_BADGE_VISIBLE_TEXT = {
    'download-microsoft-store.svg': 'Download from the Microsoft Store',
    'download-app-store.svg': 'Download on the App Store',
    'chrome-web-store.png': 'Available in the Chrome Web Store',
    'edge-add-ons.png': 'Get it from Microsoft Edge',
    'firefox-add-ons.png': 'Get the Add-on',
  };

  const badgeAnchors = [...indexHtml.matchAll(/<a\b([^>]*)>([\s\S]*?)<\/a>/g)].filter(([, , inner]) =>
    /<img\b[^>]*\bsrc="\.\/assets\/install\/[^"]+"/.test(inner),
  );
  assert.equal(badgeAnchors.length, 8, `expected 8 install badge links in index.html, found ${badgeAnchors.length}`);

  const stripMarkupTags = (markup, separator = '') => {
    let out = '';
    let inTag = false;
    for (const ch of markup) {
      if (ch === '<') {
        inTag = true;
      } else if (ch === '>') {
        inTag = false;
        if (separator) out += separator;
      } else if (!inTag) {
        out += ch;
      }
    }
    return out;
  };

  for (const [, attrs, innerHtml] of badgeAnchors) {
    const imgMatch = innerHtml.match(/<img\b([^>]*)>/);
    assert.ok(imgMatch, `badge anchor missing <img>: ${innerHtml}`);
    const src = imgMatch[1].match(/\bsrc="\.\/assets\/install\/([^"]+)"/)?.[1];
    const alt = imgMatch[1].match(/\balt="([^"]*)"/)?.[1];
    assert.ok(src, `badge <img> missing install asset src: ${imgMatch[0]}`);
    assert.ok(alt !== undefined && alt.trim().length > 0, `badge <img> missing non-empty alt: ${src}`);

    let imgVisibleText = '';
    if (src.endsWith('.svg')) {
      const svgSource = fs.readFileSync(path.join(WEBSITE_DIR, 'assets/install', src), 'utf8');
      const textNodes = [...svgSource.matchAll(/<text\b[^>]*>([\s\S]*?)<\/text>/gi)]
        .map((m) => stripMarkupTags(m[1]).trim())
        .filter(Boolean);
      if (textNodes.length > 0) {
        imgVisibleText = textNodes.join(' ');
      }
    }
    if (!imgVisibleText) {
      assert.ok(
        Object.prototype.hasOwnProperty.call(GRAPHIC_BADGE_VISIBLE_TEXT, src),
        `unmapped non-text install badge asset "${src}" must be added to GRAPHIC_BADGE_VISIBLE_TEXT`,
      );
      imgVisibleText = GRAPHIC_BADGE_VISIBLE_TEXT[src];
    }

    const siblingText = stripMarkupTags(innerHtml, ' ').trim();
    const ariaLabel = attrs.match(/\baria-label="([^"]*)"/)?.[1];
    const visibleLabel = normalize([imgVisibleText, siblingText].filter(Boolean).join(' '));
    const accessibleName = normalize(
      ariaLabel !== undefined ? ariaLabel : [alt, siblingText].filter(Boolean).join(' '),
    );

    assert.ok(
      accessibleName.includes(visibleLabel),
      `WCAG 2.5.3 Label-in-Name violation for ${src}: accessible name "${accessibleName}" must contain visible label "${visibleLabel}" (alt="${alt}")`,
    );
  }
});

test('live GitHub star counter formats counts cleanly, syncs parent link aria-label, and stays hidden on network/rate-limit errors', async () => {
  assert.equal(formatStarCount(42), '42');
  assert.equal(formatStarCount(1250), '1.3k');
  assert.equal(formatStarCount(12400), '12k');
  assert.equal(formatStarCount(NaN), '');
  assert.equal(formatStarCount(-5), '');

  const linkAttrs = new Map([['aria-label', 'GitHub repository for Suzaku']]);
  const parentLink = {
    getAttribute: (k) => linkAttrs.get(k) ?? null,
    setAttribute: (k, v) => linkAttrs.set(k, String(v)),
  };
  const badge = {
    textContent: '',
    hidden: true,
    closest: (sel) => (sel === 'a' ? parentLink : null),
  };
  // Plain object mock without closest() must also remain supported
  const plainBadge = { textContent: '', hidden: true };
  const store = new Map();
  const mockStorage = {
    getItem: (k) => store.get(k) ?? null,
    setItem: (k, v) => store.set(k, v),
  };
  const mockDoc = { querySelectorAll: () => [badge, plainBadge] };

  // Failure leaves badge hidden and keeps static Label-in-Name aria-label intact
  const failed = await initGitHubStars({
    doc: mockDoc,
    fetchImpl: async () => ({ ok: false, status: 404 }),
    storage: mockStorage,
  });
  assert.equal(failed, null);
  assert.equal(badge.hidden, true);
  assert.equal(badge.textContent, '');
  assert.equal(parentLink.getAttribute('aria-label'), 'GitHub repository for Suzaku');

  // Success populates badge, updates parent link aria-label, and caches in sessionStorage
  let fetchCount = 0;
  const ok = await initGitHubStars({
    doc: mockDoc,
    fetchImpl: async () => {
      fetchCount += 1;
      return { ok: true, json: async () => ({ stargazers_count: 1420 }) };
    },
    storage: mockStorage,
    now: () => 1000,
  });
  assert.equal(ok, 1420);
  assert.equal(badge.hidden, false);
  assert.equal(badge.textContent, '1.4k');
  assert.equal(plainBadge.hidden, false);
  assert.equal(plainBadge.textContent, '1.4k');
  assert.equal(parentLink.getAttribute('aria-label'), 'GitHub 1.4k stars for Suzaku');
  assert.equal(fetchCount, 1);

  // Subsequent call within 10-min TTL uses cache with zero fetch
  const cached = await initGitHubStars({
    doc: mockDoc,
    fetchImpl: async () => {
      fetchCount += 1;
      return { ok: true, json: async () => ({ stargazers_count: 9999 }) };
    },
    storage: mockStorage,
    now: () => 60_000,
  });
  assert.equal(cached, 1420);
  assert.equal(parentLink.getAttribute('aria-label'), 'GitHub 1.4k stars for Suzaku');
  assert.equal(fetchCount, 1);

  // Singular (1 star) and zero (0 stars) counts use proper grammar and start with "GitHub <count>"
  for (const [count, expectedLabel] of [
    [1, 'GitHub 1 star for Suzaku'],
    [0, 'GitHub 0 stars for Suzaku'],
    [128, 'GitHub 128 stars for Suzaku'],
  ]) {
    const freshAttrs = new Map([['aria-label', 'GitHub repository for Suzaku']]);
    const freshLink = {
      getAttribute: (k) => freshAttrs.get(k) ?? null,
      setAttribute: (k, v) => freshAttrs.set(k, String(v)),
    };
    const freshBadge = {
      textContent: '',
      hidden: true,
      closest: (sel) => (sel === 'a' ? freshLink : null),
    };
    const res = await initGitHubStars({
      doc: { querySelectorAll: () => [freshBadge] },
      fetchImpl: async () => ({ ok: true, json: async () => ({ stargazers_count: count }) }),
      storage: null,
    });
    assert.equal(res, count);
    assert.equal(freshBadge.textContent, String(count));
    assert.equal(freshBadge.hidden, count === 0, 'a zero is not worth showing');
    assert.equal(freshLink.getAttribute('aria-label'), expectedLabel);
  }
});

test('the hero describes the app, Why Suzaku explains the name, and pricing and Safari copy are accurate', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');

  const metaDesc = indexHtml.match(/<meta\s+name="description"\s+content="([^"]+)"/)?.[1] ?? '';
  const heroSection = indexHtml.match(/<section class="hero"[\s\S]*?<\/section>/)?.[0] ?? '';
  const heroLead = heroSection.match(/<p class="hero-lead">[\s\S]*?<\/p>/)?.[0] ?? '';

  // Hero/header must not mention A–B repeat video study
  assert.equal(/A[–-]B\s+repeat/i.test(metaDesc), false, 'meta description must not mention A–B repeat');
  assert.equal(/A[–-]B\s+repeat/i.test(heroSection), false, 'hero section must not mention A–B repeat');

  const why = indexHtml.match(/<section id="why-suzaku"[\s\S]*?<\/section>/)?.[0] ?? '';
  assert.match(why, /Suzaku \(朱雀\)[^.]*Vermilion Bird[^.]*Phoenix/i);

  // Accurate iOS App Store $3.99 one-time pricing & free macOS Safari Clipper copy
  assert.ok(indexHtml.includes('$3.99 one-time'), 'index.html should note $3.99 one-time iOS App Store pricing');
  assert.ok(indexHtml.includes('Clipper is free for Chrome, Edge, Firefox and Safari on Mac.') && indexHtml.includes('Safari on iPhone and iPad'), 'index.html should highlight free macOS Safari Clipper & iOS Safari');

  // Positioning highlights media organizer, viewer, visual library, 1M+ large libraries, and local-first AI
  assert.match(heroLead, /media organizer/i, 'hero lead should highlight media organizer positioning');
  assert.match(heroLead, /viewer/i, 'hero lead should highlight viewer positioning');
  assert.match(heroLead, /visual library/i, 'hero lead should highlight visual library positioning');
  assert.match(heroLead, /1M\+\s*files/i, 'hero lead should highlight large libraries (1M+ files)');
  assert.match(heroLead, /local-first AI/i, 'hero lead should highlight local-first AI capabilities');
});

test('every page has the GitHub link twice and the same mobile breakpoint', () => {
  for (const name of PAGES) {
    const html = read(name);
    const drawer = html.match(/<nav id="mobile-nav-drawer"[\s\S]*?<\/nav>/)?.[0] ?? '';
    assert.ok(drawer.includes('data-gh-stars'), name);
    const links = [...html.matchAll(/<a\b[^>]*class="[^"]*\bgh-star-btn\b[^"]*"[^>]*>/g)];
    assert.equal(links.length, 2, name);
    for (const [tag] of links) assert.match(tag, /\baria-label="GitHub repository for Suzaku"/);
    assert.ok(html.includes('<link rel="stylesheet" href="./styles.css">'), name);
  }
  const css = read('styles.css');
  // Em units, so the drawer also takes over at 200% text size.
  assert.ok(css.includes('@media (max-width: 76.25em)'));
  assert.match(css, /\[hidden\] \{ display: none !important; \}/);
  assert.match(css, /img, video \{ height: auto; \}/);
  assert.ok(css.includes('@media (prefers-reduced-motion: reduce)'));
  assert.match(read('privacy.html'), /href="\.\/privacy\.html" class="is-active" aria-current="page"/);
  assert.match(read('plugins.html'), /href="#directory" class="is-active" aria-current="location"/);
  assert.match(read('plugins.html'), /id="mobile-nav-drawer"[\s\S]*?href="#directory" aria-current="location"/);
});

test('the comparison table labels every cell for its stacked layout', () => {
  const body = read('index.html').match(/<table class="compare-table">[\s\S]*?<tbody>([\s\S]*?)<\/tbody>/)?.[1] ?? '';
  const cells = [...body.matchAll(/<td\b[^>]*>/g)];
  assert.ok(cells.length >= 40);
  for (const [cell] of cells) assert.ok(cell.includes('data-label="'), cell);
  assert.ok(read('styles.css').includes('content: attr(data-label);'));
});

test('the contribute section links to issues, pull requests and the guide', () => {
  const section = read('index.html').match(/<section id="contribute"[\s\S]*?<\/section>/)?.[0] ?? '';
  assert.ok(section.includes('Missing something?') && section.includes('Open a PR or issue'));
  const hrefs = new Set([...section.matchAll(/href="([^"]+)"/g)].map((m) => m[1]));
  for (const page of ['issues/new', 'pulls', 'blob/main/CONTRIBUTING.md']) {
    assert.ok(hrefs.has(`https://github.com/Fredddi43/suzaku/${page}`), page);
  }
});

test('fonts, film, clips and hero art come from this site, as the privacy policy says', () => {
  const css = read('styles.css');
  for (const name of PAGES) {
    const html = read(name);
    assert.doesNotMatch(html + css, /fonts\.(?:googleapis|gstatic)\.com|youtube|vimeo/i, name);
    assert.ok(html.includes('<link rel="preload" href="./assets/fonts/archivo-latin.woff2" as="font"'), name);
  }
  assert.match(read('privacy.html'), /Fonts, pictures, clips and the film are served from this site/);
  const local = [...(read('index.html') + read('plugins.html') + read('privacy.html')).matchAll(/(?:src|srcset|poster|data-src[a-z-]*|data-poster-tall|href)="\.\/(assets\/[^"#]+)/g)].map((m) => m[1]);
  const fromCss = [...css.matchAll(/url\('\.\/(assets\/[^']+)'\)/g)].map((m) => m[1]);
  const fromHero = ['side.bin', 'front.bin', 'side.webp', 'front.webp', 'photos.webp'].map((f) => `assets/phoenix/${f}`);
  for (const file of new Set([...local, ...fromCss, ...fromHero])) {
    assert.ok(fs.existsSync(path.join(WEBSITE_DIR, file)), `missing ${file}`);
  }
});

test('the film has captions, waits for a click and offers an upright cut', () => {
  const film = read('index.html').match(/<section id="film"[\s\S]*?<\/section>/)?.[0] ?? '';
  const video = film.match(/<video\b[^>]*>/)?.[0] ?? '';
  assert.match(video, /\bcontrols\b/, 'playable without JavaScript');
  assert.match(video, /\bpreload="none"/);
  assert.doesNotMatch(video, /\bautoplay\b/);
  assert.match(video, /data-src-tall="\.\/assets\/film\/film-vertical\.mp4"/);
  assert.match(film, /<track kind="captions" srclang="en"/);
  assert.match(read('assets/film/film.en.vtt'), /^WEBVTT/);
  assert.match(film, /<button type="button" id="film-play"[^>]*hidden>/);
});

test('silent clips load late, describe themselves and can be replayed', () => {
  const clips = read('index.html').match(/<figure[^>]*data-clip>[\s\S]*?<\/figure>/g) ?? [];
  assert.equal(clips.length, 2);
  for (const clip of clips) {
    assert.match(clip, /<video muted playsinline preload="none" width="1600" height="900" poster="[^"]+" src="[^"]+" aria-label="[^"]+">/);
    assert.match(clip, /data-clip-play>Play clip<\/button>/);
  }
});

test('the hero art is decorative, and its still image covers missing WebGL or JavaScript', () => {
  const html = read('index.html');
  const art = html.match(/<div class="hero-art" aria-hidden="true">[\s\S]*?<\/div>/)?.[0] ?? '';
  assert.match(art, /<canvas id="phoenix"><\/canvas>/);
  assert.match(art, /<img src="\.\/assets\/phoenix\/side\.webp" alt=""/);
  assert.match(read('styles.css'), /\.hero-art:not\(\.is-still\) picture \{ display: none; \}/);
  // Side view on wide screens, front view on tall ones, always clear of the top edge.
  assert.equal(phoenixLayout(1440, 900).side, true);
  assert.equal(phoenixLayout(390, 844).side, false);
  for (const [w, h] of [[390, 844], [820, 1180], [768, 1024]]) {
    const { size, offset } = phoenixLayout(w, h);
    assert.ok(offset[1] + size[1] < 0.62 * 60 * 0.85, `${w}x${h}`);
  }
});

test('brand icons avoid duplicate eager theme fetches and sync on applyPageTheme', () => {
  for (const page of ['index.html', 'plugins.html', 'privacy.html']) {
    const html = fs.readFileSync(path.join(WEBSITE_DIR, page), 'utf8');
    const withoutNoscript = html.replace(/<noscript>[\s\S]*?<\/noscript>/gi, '');
    const wraps = [...withoutNoscript.matchAll(/<span class="brand-icon-wrap"[\s\S]*?<\/span>/gi)];
    assert.ok(wraps.length >= 1, `${page} missing .brand-icon-wrap`);
    for (const [wrapHtml] of wraps) {
      const imgs = [...wrapHtml.matchAll(/<img\b[^>]*>/gi)];
      assert.equal(imgs.length, 1, `${page} .brand-icon-wrap must contain only one <img> outside <noscript>`);
      assert.ok(imgs[0][0].includes('data-brand-icon'), `${page} brand icon must carry data-brand-icon`);
      assert.equal(/\bsrc="/.test(imgs[0][0]), false, `${page} brand icon must not eagerly hardcode src before theme resolution`);
    }
  }

  const brandIconAttrs = new Map();
  const mockBrandIcon = {
    dataset: {
      srcDark: './assets/suzaku-icon-dark-64.png',
      srcLight: './assets/suzaku-icon-light-64.png',
    },
    hidden: true,
    getAttribute: (k) => brandIconAttrs.get(k) ?? null,
    setAttribute: (k, v) => brandIconAttrs.set(k, v),
  };
  const mockDoc = {
    documentElement: { dataset: {}, style: {}, classList: { add() {}, remove() {} } },
    querySelector: () => null,
    querySelectorAll: (sel) => (sel === '[data-brand-icon]' ? [mockBrandIcon] : []),
  };

  applyPageTheme('dark', { doc: mockDoc, win: null });
  assert.equal(mockBrandIcon.getAttribute('src'), './assets/suzaku-icon-dark-64.png');
  assert.equal(mockBrandIcon.hidden, false);

  applyPageTheme('light', { doc: mockDoc, win: null });
  assert.equal(mockBrandIcon.getAttribute('src'), './assets/suzaku-icon-light-64.png');
});

test('below-the-fold install badges use lazy loading, async decoding, and explicit dimensions', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const downloadsSection = indexHtml.slice(indexHtml.indexOf('<section id="downloads"'));
  assert.ok(downloadsSection.length > 0, 'downloads section not found');
  const badgeImgs = [...downloadsSection.matchAll(/<img\b[^>]*src="\.\/assets\/install\/[^"]+\.(?:png|svg)"[^>]*>/gi)].map((m) => m[0]);
  assert.equal(badgeImgs.length, 6, `expected 6 below-the-fold install badge <img> elements, found ${badgeImgs.length}`);

  for (const tag of badgeImgs) {
    assert.match(tag, /\bloading="lazy"/, `install badge missing loading="lazy": ${tag}`);
    assert.match(tag, /\bdecoding="async"/, `install badge missing decoding="async": ${tag}`);
    if (tag.includes('firefox-add-ons.png')) {
      assert.match(tag, /width="172" height="60"/);
      continue;
    }
    if (tag.includes('chrome-web-store.png') || tag.includes('edge-add-ons.png')) {
      assert.match(tag, tag.includes('edge-add-ons.png') ? /width="1178" height="312"/ : /width="340" height="96"/);
      continue;
    }
    if (tag.includes('download-microsoft-store.svg')) {
      assert.match(tag, /width="161" height="44"/);
      continue;
    }
    assert.match(tag, /width="164" height="55"/);
  }

});
