import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { createDemoEngine } from '../src/demo-engine.mjs';
import {
  captureFocusState,
  computeElementFocusKey,
  isEditableTarget,
  isInteractiveSpaceTarget,
  mountSuzakuDemo,
  restoreFocusState,
} from '../src/demo-ui.mjs';
import {
  createHeroMotionController,
  createLazyDemoLoader,
  initHeroStageSwitcher,
  wireMobileNavDrawer,
} from '../src/landing.mjs';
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
const REPO_ROOT = path.resolve(WEBSITE_DIR, '..');

/* ==========================================================================
   WCAG 2.1 Color Contrast Helpers
   ========================================================================== */

function parseCssColor(raw) {
  const s = raw.trim();
  const hex = s.match(/^#([0-9a-f]{6})$/i);
  if (hex) {
    const n = parseInt(hex[1], 16);
    return { r: (n >> 16) & 255, g: (n >> 8) & 255, b: n & 255, a: 1 };
  }
  const rgba = s.match(
    /^rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+))?\s*\)$/i,
  );
  if (rgba) {
    return {
      r: Number(rgba[1]),
      g: Number(rgba[2]),
      b: Number(rgba[3]),
      a: rgba[4] === undefined ? 1 : Number(rgba[4]),
    };
  }
  throw new Error(`Unsupported CSS color format in test: ${raw}`);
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

/* ==========================================================================
   Finding 2 (530b3a79): WCAG Contrast Verification
   ========================================================================== */

test('WCAG AA contrast: primary Vermilion buttons, muted text, and interactive borders meet thresholds', () => {
  const stylesCss = fs.readFileSync(path.join(WEBSITE_DIR, 'styles.css'), 'utf8');
  const pluginsCss = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.css'), 'utf8');

  const white = parseCssColor('#ffffff');
  const cardDark = parseCssColor('#1c1c24');

  for (const [label, css] of [
    ['styles.css', stylesCss],
    ['plugins-directory.css', pluginsCss],
  ]) {
    const rootVars = extractCssVars(css, /:root\s*\{([\s\S]*?)\n\}/);
    const lightVars = extractCssVars(css, /html\[data-page-theme="light"\]\s*\{([\s\S]*?)\n\}/);

    // Primary Vermilion gradient stops & hover stops must have >= 4.5:1 contrast with white text
    for (const token of [
      '--ember-btn-start',
      '--ember-btn-mid',
      '--ember-btn-end',
      '--ember-btn-hover-start',
      '--ember-btn-hover-mid',
      '--ember-btn-hover-end',
    ]) {
      const ratio = contrastRatio(white, parseCssColor(rootVars[token]));
      assert.ok(
        ratio >= 4.5,
        `${label} ${token} (${rootVars[token]}) vs #ffffff contrast is ${ratio.toFixed(2)}:1 (expected >= 4.5:1)`,
      );
    }

    for (const [modeName, vars] of [
      ['dark', rootVars],
      ['light', lightVars],
    ]) {
      const bgPage = parseCssColor(vars['--bg-page']);
      const bgElev = parseCssColor(vars['--bg-elev']);
      const bgSurf = parseCssColor(vars['--bg-surface']);

      for (const token of ['--ink', '--ink-2', '--ink-3']) {
        const fg = parseCssColor(vars[token]);
        for (const [bgName, bg] of [
          ['--bg-page', bgPage],
          ['--bg-elev', bgElev],
          ['--bg-surface', bgSurf],
        ]) {
          const ratio = contrastRatio(fg, bg);
          assert.ok(
            ratio >= 4.5,
            `${label} (${modeName}) ${token} (${vars[token]}) on ${bgName} contrast is ${ratio.toFixed(2)}:1 (expected >= 4.5:1)`,
          );
        }
      }

      for (const borderToken of ['--border-control', '--border-strong']) {
        const rawBorder = parseCssColor(vars[borderToken]);
        for (const [bgName, bg] of [
          ['--bg-page', bgPage],
          ['--bg-elev', bgElev],
          ['--bg-surface', bgSurf],
        ]) {
          const composited = compositeOver(rawBorder, bg);
          const ratio = contrastRatio(composited, bg);
          assert.ok(
            ratio >= 3.0,
            `${label} (${modeName}) ${borderToken} (${vars[borderToken]}) on ${bgName} contrast is ${ratio.toFixed(2)}:1 (expected >= 3.0:1)`,
          );
        }
      }
    }
  }

  // Demo dark & light theme tokens
  const demoDarkVars = extractCssVars(stylesCss, /\.demo-shell\s*\{([\s\S]*?)\n\}/);
  const demoLightVars = extractCssVars(
    stylesCss,
    /\.demo-shell\[data-theme="light"\]\s*\{([\s\S]*?)\n\}/,
  );

  for (const [themeName, vars] of [
    ['demo dark', demoDarkVars],
    ['demo light', demoLightVars],
  ]) {
    const surfaces = [
      ['--d-win', parseCssColor(vars['--d-win'])],
      ['--d-panel', parseCssColor(vars['--d-panel'])],
      ['--d-well', parseCssColor(vars['--d-well'])],
      ['--d-chip', parseCssColor(vars['--d-chip'])],
    ];
    for (const textTok of ['--d-text', '--d-text-2', '--d-text-3']) {
      const fg = parseCssColor(vars[textTok]);
      for (const [surfName, bg] of surfaces) {
        const ratio = contrastRatio(fg, bg);
        assert.ok(
          ratio >= 4.5,
          `${themeName} ${textTok} on ${surfName} contrast is ${ratio.toFixed(2)}:1 (expected >= 4.5:1)`,
        );
      }
    }

    // Solid vermilion accent button in demo
    const accentBtnRatio = contrastRatio(white, parseCssColor(vars['--d-accent-btn']));
    assert.ok(
      accentBtnRatio >= 4.5,
      `${themeName} --d-accent-btn vs #ffffff contrast is ${accentBtnRatio.toFixed(2)}:1 (expected >= 4.5:1)`,
    );

    // Active accent text contrast >= 4.5:1 against demo surfaces and composited --d-accent-soft
    const demoAccent = parseCssColor(vars['--d-accent']);
    const demoAccentSoft = parseCssColor(vars['--d-accent-soft']);
    for (const [surfName, bg] of surfaces) {
      const ratio = contrastRatio(demoAccent, bg);
      assert.ok(
        ratio >= 4.5,
        `${themeName} --d-accent (${vars['--d-accent']}) on ${surfName} contrast is ${ratio.toFixed(2)}:1 (expected >= 4.5:1)`,
      );
      if (surfName !== '--d-chip') {
        const softBg = compositeOver(demoAccentSoft, bg);
        const softRatio = contrastRatio(demoAccent, softBg);
        assert.ok(
          softRatio >= 4.5,
          `${themeName} --d-accent (${vars['--d-accent']}) on --d-accent-soft over ${surfName} contrast is ${softRatio.toFixed(2)}:1 (expected >= 4.5:1)`,
        );
      }
    }

    // Interactive border contrast >= 3:1 across surfaces
    const rawBorder = parseCssColor(vars['--d-ctl-border']);
    for (const [surfName, bg] of surfaces) {
      const composited = compositeOver(rawBorder, bg);
      const ratio = contrastRatio(composited, bg);
      assert.ok(
        ratio >= 3.0,
        `${themeName} --d-ctl-border on ${surfName} contrast is ${ratio.toFixed(2)}:1 (expected >= 3.0:1)`,
      );
    }
  }
});

/* ==========================================================================
   Finding 1 (1224b0bf) & 8 (432b8c60): Focus Preservation & Non-Dragging Controls
   ========================================================================== */

test('demo focus preservation helpers capture and restore focus keys and selection offsets', () => {
  let focusedEl = null;
  let restoredSelection = null;

  const searchInput = {
    id: 'sz-search-input',
    tagName: 'INPUT',
    selectionStart: 3,
    selectionEnd: 7,
    getAttribute: () => null,
    focus: () => {
      focusedEl = searchInput;
    },
    setSelectionRange: (s, e) => {
      restoredSelection = [s, e];
    },
  };

  const cardEl = {
    id: '',
    tagName: 'ARTICLE',
    getAttribute: (name) => (name === 'data-focus-key' ? 'card:sz-01' : null),
    focus: () => {
      focusedEl = cardEl;
    },
  };

  const cmdBtn = {
    id: '',
    tagName: 'BUTTON',
    getAttribute: (name) => (name === 'data-cmd' ? 'toggle-inspector' : null),
    focus: () => {
      focusedEl = cmdBtn;
    },
  };

  const mountEl = {
    contains: () => true,
    querySelector: (sel) => {
      if (sel === '#sz-search-input') return searchInput;
      if (sel === '[data-focus-key="card:sz-01"]') return cardEl;
      if (sel === '[data-cmd="toggle-inspector"]') return cmdBtn;
      return null;
    },
  };

  assert.deepEqual(computeElementFocusKey(searchInput), { type: 'id', value: 'sz-search-input' });
  assert.deepEqual(computeElementFocusKey(cardEl), { type: 'focus-key', value: 'card:sz-01' });
  assert.deepEqual(computeElementFocusKey(cmdBtn), {
    type: 'selector',
    value: '[data-cmd="toggle-inspector"]',
  });

  const capturedInput = captureFocusState(mountEl, searchInput);
  assert.equal(restoreFocusState(mountEl, capturedInput), true);
  assert.equal(focusedEl, searchInput);
  assert.deepEqual(restoredSelection, [3, 7]);

  const capturedCard = captureFocusState(mountEl, cardEl);
  assert.equal(restoreFocusState(mountEl, capturedCard), true);
  assert.equal(focusedEl, cardEl);

  const capturedCmd = captureFocusState(mountEl, cmdBtn);
  assert.equal(restoreFocusState(mountEl, capturedCmd), true);
  assert.equal(focusedEl, cmdBtn);
});

test('demo keyboard guards distinguish editable and interactive elements', () => {
  assert.equal(isEditableTarget({ tagName: 'INPUT' }), true);
  assert.equal(isEditableTarget({ tagName: 'TEXTAREA' }), true);
  assert.equal(isEditableTarget({ tagName: 'SELECT' }), true);
  assert.equal(isEditableTarget({ tagName: 'DIV', isContentEditable: true }), true);
  assert.equal(isEditableTarget({ tagName: 'BUTTON' }), false);

  assert.equal(isInteractiveSpaceTarget({ tagName: 'BUTTON', getAttribute: () => null, hasAttribute: () => false }), true);
  assert.equal(isInteractiveSpaceTarget({ tagName: 'DIV', getAttribute: (n) => (n === 'role' ? 'slider' : null), hasAttribute: () => false }), true);
  assert.equal(isInteractiveSpaceTarget({ tagName: 'ARTICLE', getAttribute: () => null, hasAttribute: (n) => n === 'data-item-id' }), true);
  assert.equal(isInteractiveSpaceTarget({ tagName: 'DIV', getAttribute: () => null, hasAttribute: () => false }), false);
});

test('demo engine supports non-dragging keyboard/button nudge, resize, and pan controls', () => {
  const engine = createDemoEngine();
  const card = engine.state.moodboard.cards[0];
  const origX = card.x;
  const origY = card.y;
  const origW = card.width;
  const origH = card.height;

  assert.equal(engine.nudgeMoodboardCard(card.id, 20, -16), true);
  assert.equal(card.x, origX + 20);
  assert.equal(card.y, origY - 16);

  assert.equal(engine.scaleMoodboardCard(card.id, 28), true);
  assert.equal(card.width, origW + 28);
  assert.ok(card.height > origH);

  // Locked card ignores nudge & scale
  engine.toggleMoodboardCardFlag(card.id, 'locked');
  assert.equal(engine.nudgeMoodboardCard(card.id, 10, 10), false);
  assert.equal(engine.scaleMoodboardCard(card.id, 20), false);

  // Moodboard canvas pan
  engine.panMoodboard(48, -32);
  assert.equal(engine.state.moodboard.panX, 48);
  assert.equal(engine.state.moodboard.panY, -32);

  // Darkroom viewer pan
  engine.openViewer('sz-01');
  engine.panViewer(-24, 36);
  assert.equal(engine.state.viewer.panX, -24);
  assert.equal(engine.state.viewer.panY, 36);
});

/* ==========================================================================
   Finding 3 (abbf0083): Skip Links, Shortcut Toggle, Hero Pause & Reduced Motion
   ========================================================================== */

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

/* ==========================================================================
   Finding 5 (883e6b1b & 569c50c5): Mobile Nav Drawer, Demo Slide-Over Drawers & Focusable <pre>
   ========================================================================== */

test('mobile navigation drawer, demo slide-over drawers, and keyboard-focusable template <pre> are wired', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');
  const stylesCss = fs.readFileSync(path.join(WEBSITE_DIR, 'styles.css'), 'utf8');
  const demoUi = fs.readFileSync(path.join(WEBSITE_DIR, 'src/demo-ui.mjs'), 'utf8');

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

  // Demo slide-over inspector at <=1080px must NOT use display: none
  const media1080 = stylesCss.match(/@media\s*\(max-width:\s*1080px\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
  assert.ok(media1080.includes('.d-inspector'), 'missing @media 1080px .d-inspector drawer styles');
  assert.equal(/\.d-inspector\s*\{\s*display:\s*none/.test(media1080), false, '1080px media query must not hide inspector with display: none');

  // Demo slide-over sidebar at <=720px and titlebar toggle button
  assert.ok(stylesCss.includes('.desktop-workspace.sidebar-drawer-open .d-sidebar'), 'missing slide-over sidebar drawer rule');
  assert.ok(demoUi.includes('data-cmd="toggle-sidebar"'), 'missing sidebar toggle button in demo titlebar');

  // Plugin submission template <pre> must be keyboard-focusable
  assert.ok(
    /<pre\b[^>]*class="template-pre"[^>]*tabindex="0"[^>]*aria-label="[^"]+"/.test(pluginsHtml),
    'plugins.html template <pre> must have tabindex="0" and descriptive aria-label',
  );
});

/* ==========================================================================
   Finding 4 (55bca08d), 6 (00cc5abc), 7 (ae8e090d): Semantics, Nesting, ARIA, Dialogs
   ========================================================================== */

test('plugin directory cards avoid nested interactive elements, fix heading hierarchy, and use status live region', () => {
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');
  const pluginsJs = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.mjs'), 'utf8');
  const pluginsCss = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.css'), 'utf8');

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
  assert.ok(html.includes('<button\n          type="button"\n          class="plugin-title-btn"') || html.includes('class="plugin-title-btn"'), 'card must expose dedicated button for inspecting details');
  assert.ok(html.includes('<ul class="pill-list" aria-label="Capabilities">'), 'capabilities must use semantic <ul>');
  assert.ok(html.includes('class="plugin-repo-link"'), 'repo link must be a sibling link');
  assert.ok(/\.plugin-repo-link\s*\{[\s\S]*?min-height:\s*32px/.test(pluginsCss), '.plugin-repo-link must have >= 32px hit target height');

  // Category pills updated in place (no innerHTML replacement inside updateCategoryPills)
  assert.ok(pluginsJs.includes('function updateCategoryPills()'), 'category pills must be updated in place');
  const updateFn = pluginsJs.match(/function updateCategoryPills\(\)\s*\{[\s\S]*?\n  \}/)?.[0] ?? '';
  assert.equal(updateFn.includes('.innerHTML'), false, 'updateCategoryPills must not rebuild DOM via innerHTML');
});

test('Suzaku demo exposes valid dialog ARIA, tablist/tabpanel, Label-in-Name favorite, and focus-visible controls', () => {
  const demoUi = fs.readFileSync(path.join(WEBSITE_DIR, 'src/demo-ui.mjs'), 'utf8');
  const stylesCss = fs.readFileSync(path.join(WEBSITE_DIR, 'styles.css'), 'utf8');

  // All 5 overlays/modals have role="dialog" + aria-modal="true" + aria-labelledby
  const dialogMatches = [...demoUi.matchAll(/role="dialog"[^>]*aria-modal="true"[^>]*aria-labelledby="[^"]+"/g)];
  assert.ok(dialogMatches.length >= 5, `expected at least 5 accessible dialogs in demo-ui.mjs, found ${dialogMatches.length}`);

  // Device switcher tablist/tab/tabpanel semantics
  assert.ok(demoUi.includes('role="tablist" aria-label="Device mode"'));
  assert.ok(demoUi.includes('id="sz-tab-desktop"') && demoUi.includes('aria-controls="sz-tabpanel-desktop"'));
  assert.ok(demoUi.includes('id="sz-tab-mobile"') && demoUi.includes('aria-controls="sz-tabpanel-mobile"'));
  assert.ok(demoUi.includes('id="sz-tabpanel-desktop" role="tabpanel" aria-labelledby="sz-tab-desktop"'));
  assert.ok(demoUi.includes('id="sz-tabpanel-mobile" role="tabpanel" aria-labelledby="sz-tab-mobile"'));

  // Video timeline keyboard slider semantics
  assert.ok(
    demoUi.includes('id="sz-video-timeline"') &&
      demoUi.includes('role="slider"') &&
      demoUi.includes('aria-valuemin="0"') &&
      demoUi.includes('aria-valuemax=') &&
      demoUi.includes('aria-valuenow='),
    'video timeline must have full slider ARIA semantics',
  );

  // WCAG 2.5.3 Label in Name on Favorite button: must not override visible text with "Toggle favorite"
  assert.equal(demoUi.includes('aria-label="Toggle favorite"'), false, 'favorite button must not violate WCAG 2.5.3 Label in Name');

  // Compare selects have aria-label
  assert.ok(demoUi.includes('data-cmp-pick="${side}" aria-label='), 'compare item selects must have aria-label');

  // Hover-only controls visible on keyboard focus
  assert.ok(stylesCss.includes('.media-card:focus-within .card-check'), 'card checkbox must show on :focus-within');
  assert.ok(stylesCss.includes('.mb-card:focus-within .mb-card-tools'), 'moodboard card toolbar must show on :focus-within');

  // No bare aria-label on generic <div> or <span> without a role attribute across all website files
  for (const rel of ['index.html', 'plugins.html', 'privacy.html', 'src/demo-ui.mjs', 'src/plugins-directory.mjs']) {
    const src = fs.readFileSync(path.join(WEBSITE_DIR, rel), 'utf8');
    const bare = [...src.matchAll(/<(?:div|span)\b(?![^>]*\brole=)[^>]*\baria-label=/g)];
    assert.deepEqual(
      bare.map((m) => m[0]),
      [],
      `${rel}: generic <div>/<span> must not have aria-label without an appropriate role`,
    );
  }
});

/* ==========================================================================
   Finding 9 (dc49532a): Inline Catalog Boot (Zero Duplicate Fetch)
   ========================================================================== */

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

/* ==========================================================================
   Finding 10 (00f2b27a): Landing Page Lazy Dynamic Import of Demo
   ========================================================================== */

test('landing.mjs lazily imports demo-ui.mjs via IntersectionObserver or explicit interaction', async () => {
  const landingSrc = fs.readFileSync(path.join(WEBSITE_DIR, 'src/landing.mjs'), 'utf8');
  assert.equal(
    /^import\s+.*demo-ui\.mjs/m.test(landingSrc),
    false,
    'landing.mjs must not statically import demo-ui.mjs at top level',
  );
  assert.ok(
    landingSrc.includes("import('./demo-ui.mjs')"),
    'landing.mjs must dynamically import ./demo-ui.mjs',
  );

  let loadCalls = 0;
  let mountCalls = 0;
  let observedEl = null;
  let disconnected = false;
  let observerCb = null;

  class MockIntersectionObserver {
    constructor(cb, opts) {
      observerCb = cb;
      this.opts = opts;
    }
    observe(el) {
      observedEl = el;
    }
    disconnect() {
      disconnected = true;
    }
  }

  const fakeMount = { id: 'suzaku-demo-shell' };
  const loader = createLazyDemoLoader({
    mountEl: fakeMount,
    IntersectionObserverImpl: MockIntersectionObserver,
    loadDemoModule: async () => {
      loadCalls += 1;
      return {
        mountSuzakuDemo: () => {
          mountCalls += 1;
          return { runQuickAction: () => {} };
        },
      };
    },
  });

  // Before intersection, nothing is loaded
  assert.equal(observedEl, fakeMount);
  assert.equal(loadCalls, 0);
  assert.equal(loader.isLoadingOrLoaded(), false);

  // Trigger intersection -> loads once and disconnects observer
  observerCb([{ isIntersecting: true }]);
  const [a, b] = await Promise.all([loader.ensureLoaded(), loader.ensureLoaded()]);
  assert.equal(a, b, 'concurrent ensureLoaded calls must deduplicate');
  assert.equal(loadCalls, 1);
  assert.equal(mountCalls, 1);
  assert.equal(disconnected, true);
});

/* ==========================================================================
   Finding 11 (c57406f3): Shared Validation Module (Zero Duplication)
   ========================================================================== */

test('shared plugin-validation.mjs is imported by both registry script and website with 512-char URL cap', () => {
  const registryScript = fs.readFileSync(
    path.join(REPO_ROOT, 'scripts/build_plugin_registry.mjs'),
    'utf8',
  );
  const pluginsJs = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.mjs'), 'utf8');
  const demoUi = fs.readFileSync(path.join(WEBSITE_DIR, 'src/demo-ui.mjs'), 'utf8');

  assert.ok(
    registryScript.includes("from '../website/src/plugin-validation.mjs'"),
    'build_plugin_registry.mjs must import from website/src/plugin-validation.mjs',
  );
  assert.ok(
    pluginsJs.includes("from './plugin-validation.mjs'"),
    'plugins-directory.mjs must import from ./plugin-validation.mjs',
  );
  assert.ok(
    demoUi.includes("from './plugin-validation.mjs'"),
    'demo-ui.mjs must import escapeHtml from ./plugin-validation.mjs',
  );

  // Zero duplicated implementations
  assert.equal(pluginsJs.includes('function isSafeHttpsUrl'), false);
  assert.equal(pluginsJs.includes('function isValidRepoSlug'), false);
  assert.equal(pluginsJs.includes('function escapeHtml'), false);
  assert.equal(demoUi.includes('function escapeHtml'), false);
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

/* ==========================================================================
   Round-1 Review Regressions:
   1. Focus stays inside .viewer-overlay across re-renders (viewer-fav, viewer-shortcuts, video-speed)
   2. 320px-480px overflow fixes on plugins.html & gallery-grid
   3. WCAG 2.5.3 Label-in-Name & non-inverted aria-pressed on toggle buttons
   4. Modifier-key guards in mountEl keydown (Ctrl/Cmd+0, Ctrl/Cmd++, Alt+ArrowLeft)
   ========================================================================== */

test('Darkroom Viewer controls keep unique focus keys so re-renders never pull focus onto background controls', () => {
  const demoUi = fs.readFileSync(path.join(WEBSITE_DIR, 'src/demo-ui.mjs'), 'utf8');

  // Unique focus keys distinguish Darkroom Viewer controls from Titlebar & Inspector controls
  assert.ok(demoUi.includes('data-cmd="toggle-shortcuts" data-focus-key="titlebar-shortcuts"'));
  assert.ok(demoUi.includes('data-cmd="toggle-fav" data-focus-key="inspector-fav"'));
  assert.ok(demoUi.includes('data-cmd="toggle-fav" data-focus-key="viewer-fav"'));
  assert.ok(demoUi.includes('data-cmd="toggle-shortcuts" data-focus-key="viewer-shortcuts"'));
  assert.ok(demoUi.includes('data-video-speed="1" data-focus-key="video-speed"'));

  // Simulate background titlebar/inspector controls existing earlier in DOM than .viewer-overlay controls
  const focusLog = [];
  const bgFav = {
    id: '',
    getAttribute: (n) => (n === 'data-cmd' ? 'toggle-fav' : n === 'data-focus-key' ? 'inspector-fav' : null),
    focus: () => focusLog.push('inspector-fav'),
  };
  const viewerFav = {
    id: '',
    getAttribute: (n) => (n === 'data-cmd' ? 'toggle-fav' : n === 'data-focus-key' ? 'viewer-fav' : null),
    focus: () => focusLog.push('viewer-fav'),
  };
  const bgShortcuts = {
    id: '',
    getAttribute: (n) => (n === 'data-cmd' ? 'toggle-shortcuts' : n === 'data-focus-key' ? 'titlebar-shortcuts' : null),
    focus: () => focusLog.push('titlebar-shortcuts'),
  };
  const viewerShortcuts = {
    id: '',
    getAttribute: (n) => (n === 'data-cmd' ? 'toggle-shortcuts' : n === 'data-focus-key' ? 'viewer-shortcuts' : null),
    focus: () => focusLog.push('viewer-shortcuts'),
  };
  const videoSpeed = {
    id: '',
    getAttribute: (n) => (n === 'data-video-speed' ? '1' : n === 'data-focus-key' ? 'video-speed' : null),
    focus: () => focusLog.push('video-speed'),
  };

  const elementsByKey = new Map([
    ['inspector-fav', bgFav],
    ['viewer-fav', viewerFav],
    ['titlebar-shortcuts', bgShortcuts],
    ['viewer-shortcuts', viewerShortcuts],
    ['video-speed', videoSpeed],
  ]);

  const mountEl = {
    contains: () => true,
    querySelector: (sel) => {
      const m = sel.match(/^\[data-focus-key="([^"]+)"\]$/);
      if (m) return elementsByKey.get(m[1]) || null;
      if (sel === '[data-cmd="toggle-fav"]') return bgFav;
      if (sel === '[data-cmd="toggle-shortcuts"]') return bgShortcuts;
      return null;
    },
  };

  for (const [expectedKey, el] of [
    ['viewer-fav', viewerFav],
    ['viewer-shortcuts', viewerShortcuts],
    ['video-speed', videoSpeed],
  ]) {
    const captured = captureFocusState(mountEl, el);
    assert.deepEqual(captured?.key, { type: 'focus-key', value: expectedKey });
    assert.equal(restoreFocusState(mountEl, captured), true);
  }
  assert.deepEqual(focusLog, ['viewer-fav', 'viewer-shortcuts', 'video-speed']);
});

test('narrow viewport CSS prevents clipping on plugins.html template header, nav at 320px, and gallery-grid', () => {
  const pluginsCss = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.css'), 'utf8');
  const stylesCss = fs.readFileSync(path.join(WEBSITE_DIR, 'styles.css'), 'utf8');

  assert.ok(
    /\.template-header\s*\{[\s\S]*?flex-wrap:\s*wrap;/.test(pluginsCss),
    '.template-header must wrap on narrow viewports',
  );
  assert.ok(
    /\.template-header\s*>\s*span\s*\{[\s\S]*?overflow-wrap:\s*anywhere;/.test(pluginsCss),
    '.template-header filename span must allow wrapping',
  );
  const media480 = pluginsCss.match(/@media\s*\(max-width:\s*480px\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
  assert.ok(
    /\.nav-actions\s+\.btn-primary\s*\{\s*display:\s*none;/.test(media480) ||
      /\.nav-actions\s+\.btn-ghost,\s*\.nav-actions\s+\.btn-primary\s*\{\s*display:\s*none;/.test(media480),
    'plugins-directory.css <=480px must hide .nav-actions .btn-primary to prevent 320px nav overflow',
  );
  assert.ok(
    stylesCss.includes('minmax(min(var(--card-min, 200px), 100%), 1fr)'),
    '.gallery-grid must clamp column min width to 100% on narrow viewports',
  );
});

test('toggle buttons satisfy WCAG 2.5.3 Label-in-Name with non-inverted aria-pressed semantics', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');
  const demoUi = fs.readFileSync(path.join(WEBSITE_DIR, 'src/demo-ui.mjs'), 'utf8');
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

  // Demo titlebar & viewer shortcut toggles: no inverted Disable/Enable verb combined with aria-pressed
  assert.equal(demoUi.includes('Disable single-key keyboard shortcuts'), false);
  assert.equal(demoUi.includes('Enable single-key keyboard shortcuts'), false);
  assert.ok(demoUi.includes('data-focus-key="titlebar-shortcuts" aria-pressed="${state.shortcutsEnabled}" title="Single-key shortcuts">Keys</button>'));
  assert.ok(demoUi.includes('data-focus-key="viewer-shortcuts" aria-pressed="${state.shortcutsEnabled}" title="Single-key shortcuts">Keys</button>'));
  assert.equal(
    /data-focus-key="viewer-shortcuts"[^>]*\baria-label=/.test(demoUi),
    false,
    'viewer-shortcuts button must not override visible "Keys" text with aria-label',
  );
});

test('Darkroom Viewer controls satisfy WCAG 2.2 SC 2.5.3 Label in Name', () => {
  const fakeMount = {
    dataset: {},
    innerHTML: '',
    classList: { toggle() {} },
    addEventListener() {},
    querySelector: () => null,
    contains: () => false,
  };
  const demo = mountSuzakuDemo(fakeMount);
  demo.engine.openViewer('sz-01');
  demo.render();

  const html = fakeMount.innerHTML;

  // viewer-shortcuts preserves visible "Keys" as its accessible name (no overriding aria-label)
  const viewerShortcutsMatch = html.match(
    /<button\b([^>]*data-focus-key="viewer-shortcuts"[^>]*)>([\s\S]*?)<\/button>/,
  );
  assert.ok(viewerShortcutsMatch, 'rendered viewer overlay must contain viewer-shortcuts button');
  assert.equal(
    /\baria-label=/.test(viewerShortcutsMatch[1]),
    false,
    'viewer-shortcuts must not have aria-label overriding visible label "Keys"',
  );
  assert.match(
    viewerShortcutsMatch[1],
    /\btitle="Single-key shortcuts"/,
    'viewer-shortcuts must expose title="Single-key shortcuts" tooltip',
  );
  assert.equal(viewerShortcutsMatch[2].trim(), 'Keys');

  // Every .filmstrip-thumb accessible name starts with its visible numeric index without parentheses
  const thumbMatches = [
    ...html.matchAll(/<button\b([^>]*class="filmstrip-thumb[^"]*"[^>]*)>([\s\S]*?)<\/button>/g),
  ];
  assert.ok(thumbMatches.length >= 12, `expected at least 12 filmstrip thumbnails, found ${thumbMatches.length}`);
  thumbMatches.forEach(([, attrs, inner], index) => {
    const ariaLabel = attrs.match(/\baria-label="([^"]*)"/)?.[1] ?? '';
    const visibleIdx = inner.match(/<span class="filmstrip-idx">([^<]+)<\/span>/)?.[1]?.trim() ?? '';
    assert.equal(visibleIdx, String(index + 1), 'filmstrip thumbnail must render 1-based visible index');
    assert.ok(
      ariaLabel.startsWith(`${visibleIdx} of ${thumbMatches.length}, View `),
      `filmstrip-thumb aria-label "${ariaLabel}" must begin with "${visibleIdx} of ${thumbMatches.length}, View "`,
    );
    assert.equal(
      ariaLabel.includes('(') || ariaLabel.includes(')'),
      false,
      `filmstrip-thumb aria-label "${ariaLabel}" must not wrap visible index in parentheses`,
    );
  });
});

test('Demo color swatches and star rating buttons meet WCAG 2.2 SC 2.5.8 target size (>= 24x24px)', () => {
  const stylesCss = fs.readFileSync(path.join(WEBSITE_DIR, 'styles.css'), 'utf8');
  const demoUi = fs.readFileSync(path.join(WEBSITE_DIR, 'src/demo-ui.mjs'), 'utf8');

  const extractPx = (block, prop) => {
    const m = block.match(new RegExp(`(?:^|[;\\s])${prop}\\s*:\\s*(\\d+(?:\\.\\d+)?)px\\s*;`));
    return m ? Number(m[1]) : null;
  };

  // .d-swatch-btn hit box >= 24x24px, transparent background, visual dot rendered via ::before using --swatch-color
  const swatchBtnBlock = stylesCss.match(/\.d-swatch-btn\s*\{([\s\S]*?)\}/)?.[1] ?? '';
  assert.ok(swatchBtnBlock, 'styles.css must define .d-swatch-btn');
  assert.ok((extractPx(swatchBtnBlock, 'min-width') ?? 0) >= 24, '.d-swatch-btn min-width must be >= 24px');
  assert.ok((extractPx(swatchBtnBlock, 'min-height') ?? 0) >= 24, '.d-swatch-btn min-height must be >= 24px');
  assert.ok((extractPx(swatchBtnBlock, 'width') ?? 0) >= 24, '.d-swatch-btn width must be >= 24px');
  assert.ok((extractPx(swatchBtnBlock, 'height') ?? 0) >= 24, '.d-swatch-btn height must be >= 24px');
  assert.match(swatchBtnBlock, /background:\s*transparent;/, '.d-swatch-btn must keep transparent outer hit box');

  const swatchBeforeBlock = stylesCss.match(/\.d-swatch-btn::before\s*\{([\s\S]*?)\}/)?.[1] ?? '';
  assert.ok(swatchBeforeBlock, 'styles.css must define .d-swatch-btn::before');
  assert.match(
    swatchBeforeBlock,
    /background:\s*var\(--swatch-color\);/,
    '.d-swatch-btn::before must paint swatch dot via var(--swatch-color)',
  );

  const swatchActiveBeforeBlock = stylesCss.match(/\.d-swatch-btn\.is-active::before\s*\{([\s\S]*?)\}/)?.[1] ?? '';
  assert.ok(swatchActiveBeforeBlock, 'styles.css must move active swatch ring/scale onto .d-swatch-btn.is-active::before');

  // Markup passes --swatch-color instead of inline background
  assert.ok(
    demoUi.includes('style="--swatch-color:${s.hex}"'),
    'demo-ui.mjs must pass --swatch-color custom property to .d-swatch-btn',
  );
  assert.equal(
    /class="d-swatch-btn[\s\S]{0,120}style="background:/.test(demoUi),
    false,
    'demo-ui.mjs must not set inline background directly on .d-swatch-btn',
  );

  // .d-star-btn hit box >= 24x24px
  const starBtnBlock = stylesCss.match(/\.d-star-btn\s*\{([\s\S]*?)\}/)?.[1] ?? '';
  assert.ok(starBtnBlock, 'styles.css must define .d-star-btn');
  assert.ok((extractPx(starBtnBlock, 'min-width') ?? 0) >= 24, '.d-star-btn min-width must be >= 24px');
  assert.ok((extractPx(starBtnBlock, 'min-height') ?? 0) >= 24, '.d-star-btn min-height must be >= 24px');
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

test('all 26 install and store badge links in index.html satisfy WCAG 2.5.3 Label-in-Name', () => {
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
  assert.equal(badgeAnchors.length, 26, `expected 26 install badge links in index.html, found ${badgeAnchors.length}`);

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

test('mountEl keydown handler does not hijack browser modifier shortcuts (Ctrl/Cmd+0, Ctrl/Cmd++, Alt+ArrowLeft)', () => {
  const fakeMount = {
    dataset: {},
    innerHTML: '',
    classList: { toggle() {} },
    addEventListener() {},
    querySelector: () => null,
    contains: () => false,
  };

  const demo = mountSuzakuDemo(fakeMount);
  demo.engine.state.activeView = 'moodboard';
  demo.engine.openViewer('sz-04');
  demo.engine.state.viewer.zoom = 2;

  const origCard = { ...demo.engine.state.moodboard.cards[0] };
  const origPanX = demo.engine.state.moodboard.panX;
  const origZoom = demo.engine.state.moodboard.zoom;
  const origVideoTime = demo.engine.state.viewer.video.currentTime;
  const origViewerPanX = demo.engine.state.viewer.panX;

  const makeTarget = ({ id = '', attrs = {} }) => ({
    id,
    hasAttribute: (k) => Object.prototype.hasOwnProperty.call(attrs, k),
    getAttribute: (k) => (Object.prototype.hasOwnProperty.call(attrs, k) ? attrs[k] : null),
    closest: () => null,
  });

  const cases = [
    { target: makeTarget({ id: 'sz-mb-viewport' }), key: '0', ctrlKey: true },
    { target: makeTarget({ id: 'sz-mb-viewport' }), key: '0', metaKey: true },
    { target: makeTarget({ id: 'sz-mb-viewport' }), key: '+', ctrlKey: true },
    { target: makeTarget({ id: 'sz-mb-viewport' }), key: 'ArrowLeft', altKey: true },
    { target: makeTarget({ attrs: { 'data-mb-card': origCard.id } }), key: '+', ctrlKey: true },
    { target: makeTarget({ attrs: { 'data-mb-card': origCard.id } }), key: '+', metaKey: true },
    { target: makeTarget({ attrs: { 'data-mb-card': origCard.id } }), key: 'ArrowLeft', altKey: true },
    { target: makeTarget({ id: 'sz-video-timeline' }), key: 'ArrowLeft', altKey: true },
    { target: makeTarget({ id: 'sz-video-timeline' }), key: 'ArrowRight', altKey: true },
    { target: makeTarget({ id: 'sz-viewer-stage' }), key: 'ArrowLeft', altKey: true },
    { target: makeTarget({ id: 'sz-viewer-stage' }), key: 'ArrowRight', altKey: true },
  ];

  for (const c of cases) {
    let prevented = false;
    let stopped = false;
    demo.handleMountKeydown({
      target: c.target,
      key: c.key,
      ctrlKey: Boolean(c.ctrlKey),
      metaKey: Boolean(c.metaKey),
      altKey: Boolean(c.altKey),
      shiftKey: false,
      preventDefault: () => {
        prevented = true;
      },
      stopPropagation: () => {
        stopped = true;
      },
    });
    assert.equal(prevented, false, `Modifier combo ${JSON.stringify({ key: c.key, ctrlKey: c.ctrlKey, metaKey: c.metaKey, altKey: c.altKey })} must not call preventDefault`);
    assert.equal(stopped, false, `Modifier combo ${c.key} must not call stopPropagation`);
  }

  // Verify no widget state was mutated by the modifier combos
  assert.equal(demo.engine.state.moodboard.cards[0].x, origCard.x);
  assert.equal(demo.engine.state.moodboard.cards[0].width, origCard.width);
  assert.equal(demo.engine.state.moodboard.panX, origPanX);
  assert.equal(demo.engine.state.moodboard.zoom, origZoom);
  assert.equal(demo.engine.state.viewer.video.currentTime, origVideoTime);
  assert.equal(demo.engine.state.viewer.panX, origViewerPanX);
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
    assert.equal(freshLink.getAttribute('aria-label'), expectedLabel);
  }
});

test('PR #242 Round-1 review regressions: [hidden] overrides, responsive inspector-closed specificity, and plugins reduced-motion', () => {
  const stylesCss = fs.readFileSync(path.join(WEBSITE_DIR, 'styles.css'), 'utf8');
  const pluginsCss = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.css'), 'utf8');
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const landingJs = fs.readFileSync(path.join(WEBSITE_DIR, 'src/landing.mjs'), 'utf8');
  const pluginsJs = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.mjs'), 'utf8');
  const demoUi = fs.readFileSync(path.join(WEBSITE_DIR, 'src/demo-ui.mjs'), 'utf8');
  const privacyHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'privacy.html'), 'utf8');

  // 1 & 2: Explicit [hidden] { display: none !important; } in both stylesheets so display: block / inline-flex never overrides [hidden]
  assert.match(stylesCss, /\[hidden\]\s*\{\s*display:\s*none\s*!important;\s*\}/);
  assert.match(pluginsCss, /\[hidden\]\s*\{\s*display:\s*none\s*!important;\s*\}/);

  // Hero override screenshot is lazy-loaded and hero-shot toggles maintain aria-pressed
  assert.ok(
    /<img\b[^>]*class="hero-shot-override"[^>]*loading="lazy"[^>]*hidden/.test(indexHtml),
    'hero-shot-override image must have loading="lazy" and hidden',
  );
  assert.ok(indexHtml.includes('data-hero-shot="auto" aria-pressed="true"'));
  assert.ok(landingJs.includes("b.setAttribute('aria-pressed', String(active))"));

  // 3: .desktop-workspace.inspector-closed explicitly included in <=1080px and <=720px media queries
  const media1080 = stylesCss.match(/@media\s*\(max-width:\s*1080px\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
  const media720 = stylesCss.match(/@media\s*\(max-width:\s*720px\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
  assert.match(
    media1080,
    /\.desktop-workspace,\s*\.desktop-workspace\.inspector-closed\s*\{\s*grid-template-columns:\s*210px\s+minmax\(0,\s*1fr\);/,
    '<=1080px media query must match .desktop-workspace.inspector-closed specificity',
  );
  assert.match(
    media720,
    /\.desktop-workspace,\s*\.desktop-workspace\.inspector-closed\s*\{\s*grid-template-columns:\s*minmax\(0,\s*1fr\);/,
    '<=720px media query must match .desktop-workspace.inspector-closed specificity',
  );

  // 4: plugins-directory.css honors prefers-reduced-motion and html[data-motion-paused="true"]
  assert.ok(pluginsCss.includes('@media (prefers-reduced-motion: reduce)'), 'plugins-directory.css missing prefers-reduced-motion rule');
  assert.ok(pluginsCss.includes('html[data-motion-paused="true"]'), 'plugins-directory.css missing data-motion-paused rule');

  // Polish checks: no dead wireMobileNavDrawer in plugins-directory.mjs, CSS.escape guard, Google Fonts disclosed in privacy.html, motionPaused check & shortcuts trigger in demo-ui.mjs
  assert.equal(pluginsJs.includes('function wireMobileNavDrawer'), false, 'dead wireMobileNavDrawer should be removed from plugins-directory.mjs');
  assert.ok(pluginsJs.includes('CSS.escape'), 'plugins-directory.mjs should escape closedId in querySelector');
  assert.ok(privacyHtml.includes('fonts.googleapis.com'), 'privacy.html should transparently disclose Google Fonts');
  assert.ok(demoUi.includes("dataset?.motionPaused === 'true'"), 'demo-ui.mjs syncVideoLoop must pause when motionPaused is true');
  assert.ok(demoUi.includes('data-cmd="open-shortcuts"'), 'demo-ui.mjs must expose a button to open shortcuts modal');
  assert.ok(demoUi.includes('id="sz-video-timecode"'), 'demo-ui.mjs must update visible video timecode');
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
  assert.ok(indexHtml.includes('Clipper is free for Chrome, Edge, Firefox and Safari on Mac.') && indexHtml.includes('Safari · iPhone &amp; iPad'), 'index.html should highlight free macOS Safari Clipper & iOS Safari');

  // Positioning highlights media organizer, viewer, visual library, 1M+ large libraries, and local-first AI
  assert.match(heroLead, /media organizer/i, 'hero lead should highlight media organizer positioning');
  assert.match(heroLead, /viewer/i, 'hero lead should highlight viewer positioning');
  assert.match(heroLead, /visual library/i, 'hero lead should highlight visual library positioning');
  assert.match(heroLead, /1M\+\s*files/i, 'hero lead should highlight large libraries (1M+ files)');
  assert.match(heroLead, /local-first AI/i, 'hero lead should highlight local-first AI capabilities');
});

test('mobile overhaul: responsive layout rules, comparison cards, demo mobile drawers, and contribution callout', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');
  const privacyHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'privacy.html'), 'utf8');
  const stylesCss = fs.readFileSync(path.join(WEBSITE_DIR, 'styles.css'), 'utf8');
  const pluginsCss = fs.readFileSync(path.join(WEBSITE_DIR, 'src/plugins-directory.css'), 'utf8');
  const demoUi = fs.readFileSync(path.join(WEBSITE_DIR, 'src/demo-ui.mjs'), 'utf8');

  // 1. Global img height: auto prevents aspect-ratio distortion on mobile viewports
  assert.match(stylesCss, /\bimg\s*\{\s*height:\s*auto;\s*\}/, 'styles.css must set img { height: auto; }');

  // 2. Mobile nav drawer carries GitHub star counter on all 3 pages, uses >=44px tap targets,
  //    and all 6 .gh-star-btn anchors satisfy WCAG 2.5.3 Label-in-Name before hydration
  for (const [name, html] of [
    ['index.html', indexHtml],
    ['plugins.html', pluginsHtml],
    ['privacy.html', privacyHtml],
  ]) {
    const drawer = html.match(/<nav id="mobile-nav-drawer"[\s\S]*?<\/nav>/)?.[0] ?? '';
    assert.ok(drawer.includes('data-gh-stars'), `${name} mobile nav drawer should expose live GitHub star badge`);
    const ghStarLinks = [...html.matchAll(/<a\b[^>]*class="[^"]*\bgh-star-btn\b[^"]*"[^>]*>/g)].map((m) => m[0]);
    assert.equal(ghStarLinks.length, 2, `${name} should contain 2 .gh-star-btn anchors (desktop header + mobile drawer)`);
    for (const tag of ghStarLinks) {
      assert.match(
        tag,
        /\baria-label="GitHub repository for Suzaku"/,
        `${name} .gh-star-btn must start accessible name with visible "GitHub" label: ${tag}`,
      );
    }
  }
  assert.match(stylesCss, /\.mobile-nav-drawer\s*>\s*a\s*\{[\s\S]*?min-height:\s*44px;/);
  assert.match(pluginsCss, /\.mobile-nav-drawer\s*>\s*a\s*\{[\s\S]*?min-height:\s*44px;/);

  // 3. Comparison table exposes data-label attributes on every <td> and stacks cleanly on <=720px
  const tbody = indexHtml.match(/<table class="compare-table">[\s\S]*?<tbody>([\s\S]*?)<\/tbody>/)?.[1] ?? '';
  const tdMatches = [...tbody.matchAll(/<td\b[^>]*>/g)];
  assert.ok(tdMatches.length >= 40, 'expected comparison table cells');
  for (const m of tdMatches) {
    assert.ok(m[0].includes('data-label="'), `comparison table cell missing data-label: ${m[0]}`);
  }
  assert.ok(stylesCss.includes('content: attr(data-label);'), 'styles.css must render data-label cards on mobile');

  // 4. Interactive demo mobile ergonomics: closes inspector by default at <=1080px, 2-col grid, scrim, visibility:hidden off-screen
  assert.ok(demoUi.includes('window.innerWidth <= 1080'), 'demo-ui.mjs should align initial inspectorOpen=false with <=1080px breakpoint');
  assert.ok(demoUi.includes('data-cmd="close-drawers"'), 'demo-ui.mjs should wire close-drawers scrim/button');
  assert.ok(stylesCss.includes('grid-template-columns: repeat(2, minmax(0, 1fr));'), 'styles.css should render 2-column gallery on mobile');

  const media1080 = stylesCss.match(/@media\s*\(max-width:\s*1080px\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
  assert.match(
    media1080,
    /\.desktop-workspace\.inspector-closed\s+\.d-inspector\s*\{[\s\S]*?visibility:\s*hidden;[\s\S]*?pointer-events:\s*none;/,
    'closed off-screen .d-inspector at <=1080px must set visibility: hidden and pointer-events: none',
  );
  const media720 = stylesCss.match(/@media\s*\(max-width:\s*720px\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
  assert.match(
    media720,
    /\.desktop-workspace\s+\.d-sidebar\s*\{[\s\S]*?visibility:\s*hidden;[\s\S]*?pointer-events:\s*none;/,
    'closed off-screen .d-sidebar at <=720px must set visibility: hidden and pointer-events: none',
  );
  assert.match(
    media720,
    /\.desktop-workspace\.sidebar-drawer-open\s+\.d-sidebar\s*\{[\s\S]*?visibility:\s*visible;[\s\S]*?pointer-events:\s*auto;/,
    'open .d-sidebar at <=720px must restore visibility: visible and pointer-events: auto',
  );

  // Verify Escape dismisses open slide-over drawers and restores focus to triggering toggle button (before exiting fullscreen)
  const focusedButtons = [];
  const sidebarToggleBtn = { focus: () => focusedButtons.push('toggle-sidebar') };
  const inspectorToggleBtn = { focus: () => focusedButtons.push('toggle-inspector') };
  const fakeMount = {
    dataset: {},
    innerHTML: '',
    classList: { toggle() {} },
    addEventListener() {},
    querySelector: (sel) => {
      if (sel === '[data-cmd="toggle-sidebar"]') return sidebarToggleBtn;
      if (sel === '[data-cmd="toggle-inspector"]') return inspectorToggleBtn;
      return null;
    },
    contains: () => false,
  };
  const narrowDemo = mountSuzakuDemo(fakeMount, { getViewportWidth: () => 1024 });
  assert.equal(narrowDemo.engine.state.inspectorOpen, false, 'inspector must start closed at 1024px');

  narrowDemo.engine.state.fullscreen = true;
  narrowDemo.engine.state.sidebarOpen = true;
  narrowDemo.handleMountKeydown({ key: 'Escape', ctrlKey: false, metaKey: false, altKey: false });
  assert.equal(narrowDemo.engine.state.sidebarOpen, false, 'Escape should close open sidebar drawer');
  assert.equal(narrowDemo.engine.state.fullscreen, true, 'Escape should dismiss drawer before exiting fullscreen');
  assert.equal(focusedButtons.at(-1), 'toggle-sidebar', 'Escape closing sidebar should restore focus to sidebar toggle');

  narrowDemo.engine.state.inspectorOpen = true;
  narrowDemo.handleMountKeydown({ key: 'Escape', ctrlKey: false, metaKey: false, altKey: false });
  assert.equal(narrowDemo.engine.state.inspectorOpen, false, 'Escape should close open inspector drawer on <=1080px');
  assert.equal(narrowDemo.engine.state.fullscreen, true, 'Escape should dismiss inspector drawer before exiting fullscreen');
  assert.equal(focusedButtons.at(-1), 'toggle-inspector', 'Escape closing inspector should restore focus to inspector toggle');

  // 5. Plugins directory mobile SVG & 76.25em navbar breakpoint + wrapping rules for 200% text resize
  assert.match(pluginsCss, /\.source-feed-note\s+svg\s*\{[\s\S]*?flex-shrink:\s*0;/);
  for (const [label, css] of [
    ['styles.css', stylesCss],
    ['plugins-directory.css', pluginsCss],
  ]) {
    assert.ok(css.includes('@media (max-width: 76.25em)'), `${label} must switch navbar to mobile drawer at <=76.25em`);
    assert.equal(css.includes('@media (max-width: 1220px)'), false, `${label} must use em breakpoint instead of 1220px for 200% text resize`);
    assert.match(css, /\.site-nav\s*\{[\s\S]*?flex-wrap:\s*wrap;/, `${label} .site-nav must allow flex wrapping`);
    assert.match(css, /\.nav-actions\s*\{[\s\S]*?flex-wrap:\s*wrap;/, `${label} .nav-actions must allow flex wrapping`);
    assert.match(
      css,
      /\.mobile-nav-drawer-actions\s*\{[\s\S]*?flex-wrap:\s*wrap;/,
      `${label} .mobile-nav-drawer-actions must allow flex wrapping`,
    );
    assert.match(css, /\.site-nav-wrap\s*\{[\s\S]*?display:\s*flex;[\s\S]*?flex-direction:\s*column;[\s\S]*?max-height:\s*calc\(100dvh\s*-\s*20px\);/, `${label} .site-nav-wrap must bound drawer height cleanly inside the viewport`);
    assert.match(css, /\.site-nav\s*\{[\s\S]*?border-radius:\s*28px;/, `${label} .site-nav must use 28px border-radius so wrapped rows never distort into an oval`);
  }

  // 6. Prominent "Missing something? Open a PR or issue" section with exact href matching
  const contributeSection = indexHtml.match(/<section id="contribute"[\s\S]*?<\/section>/)?.[0] ?? '';
  assert.ok(contributeSection.includes('Missing something?'), 'index.html missing "Missing something?" section');
  assert.ok(contributeSection.includes('Open a PR or issue'), 'index.html missing "Open a PR or issue" copy');
  const contributeHrefs = new Set(
    [...contributeSection.matchAll(/href="([^"]+)"/g)].map((m) => m[1]),
  );
  assert.ok(
    contributeHrefs.has('https://github.com/Fredddi43/suzaku/issues/new'),
    'contribute section must link to GitHub new issue URL',
  );
  assert.ok(
    contributeHrefs.has('https://github.com/Fredddi43/suzaku/pulls'),
    'contribute section must link to GitHub pull requests URL',
  );
  assert.ok(
    contributeHrefs.has('https://github.com/Fredddi43/suzaku/blob/main/CONTRIBUTING.md'),
    'contribute section must link to CONTRIBUTING.md',
  );
});

test('prose links are underlined with WCAG AA ember-ink contrast and active nav links distinguish pages from locations', () => {
  const stylesCss = fs.readFileSync(path.join(WEBSITE_DIR, 'styles.css'), 'utf8');
  const privacyHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'privacy.html'), 'utf8');
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');

  // 1. .prose-body link rules: persistent underline, --ember-ink color, hover and focus-visible states
  const proseLinkBlock = stylesCss.match(/\.prose-body\s+a\s*\{([\s\S]*?)\}/)?.[1] ?? '';
  assert.ok(proseLinkBlock, 'styles.css must define a .prose-body a rule');
  assert.match(proseLinkBlock, /color:\s*var\(--ember-ink\);/, '.prose-body a must set color: var(--ember-ink)');
  assert.match(proseLinkBlock, /text-decoration:\s*underline;/, '.prose-body a must set text-decoration: underline');
  assert.match(proseLinkBlock, /text-underline-offset:\s*0\.2em;/, '.prose-body a must set text-underline-offset: 0.2em');
  assert.match(proseLinkBlock, /text-decoration-thickness:\s*1px;/, '.prose-body a must set text-decoration-thickness: 1px');

  const proseLinkHoverBlock = stylesCss.match(/\.prose-body\s+a:hover\s*\{([\s\S]*?)\}/)?.[1] ?? '';
  assert.ok(proseLinkHoverBlock, 'styles.css must define a .prose-body a:hover rule');
  assert.match(proseLinkHoverBlock, /color:\s*var\(--ink\);/, '.prose-body a:hover must set color: var(--ink)');
  assert.match(
    proseLinkHoverBlock,
    /text-decoration-thickness:\s*2px;/,
    '.prose-body a:hover must set text-decoration-thickness: 2px',
  );

  const proseLinkFocusBlock = stylesCss.match(/\.prose-body\s+a:focus-visible\s*\{([\s\S]*?)\}/)?.[1] ?? '';
  assert.ok(proseLinkFocusBlock, 'styles.css must define a .prose-body a:focus-visible rule');
  assert.match(
    proseLinkFocusBlock,
    /border-radius:\s*2px;/,
    '.prose-body a:focus-visible must set border-radius: 2px',
  );

  // Verify --ember-ink on --bg-surface meets WCAG AA (>= 4.5:1) in both dark and light themes
  const rootVars = extractCssVars(stylesCss, /:root\s*\{([\s\S]*?)\n\}/);
  const lightVars = extractCssVars(stylesCss, /html\[data-page-theme="light"\]\s*\{([\s\S]*?)\n\}/);
  for (const [modeName, vars] of [
    ['dark', rootVars],
    ['light', lightVars],
  ]) {
    const ratio = contrastRatio(parseCssColor(vars['--ember-ink']), parseCssColor(vars['--bg-surface']));
    assert.ok(
      ratio >= 4.5,
      `styles.css (${modeName}) --ember-ink (${vars['--ember-ink']}) on --bg-surface contrast is ${ratio.toFixed(2)}:1 (expected >= 4.5:1)`,
    );
  }

  // 2. privacy.html must not rely on inline text-decoration styles
  assert.equal(
    /style="[^"]*text-decoration/i.test(privacyHtml),
    false,
    'privacy.html must not use inline text-decoration styles',
  );

  assert.match(privacyHtml, /href="\.\/privacy\.html" class="is-active" aria-current="page"/);
  assert.match(pluginsHtml, /href="#directory" class="is-active" aria-current="location"/);
  assert.match(pluginsHtml, /id="mobile-nav-drawer"[\s\S]*?href="#directory" aria-current="location"/);
});

test('Google Fonts load asynchronously with noscript fallback across all three pages', () => {
  for (const page of ['index.html', 'plugins.html', 'privacy.html']) {
    const html = fs.readFileSync(path.join(WEBSITE_DIR, page), 'utf8');
    assert.ok(
      html.includes('<link rel="preconnect" href="https://fonts.googleapis.com">'),
      `${page} missing fonts.googleapis.com preconnect`,
    );
    assert.ok(
      html.includes('<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>'),
      `${page} missing fonts.gstatic.com preconnect`,
    );

    const withoutNoscript = html.replace(/<noscript>[\s\S]*?<\/noscript>/gi, '');
    const fontLinks = [...withoutNoscript.matchAll(/<link\b[^>]*fonts\.googleapis\.com\/css2[^>]*>/gi)];
    assert.equal(fontLinks.length, 1, `${page} must have exactly one non-noscript Google Fonts stylesheet link`);
    const tag = fontLinks[0][0];
    assert.match(tag, /\bmedia="print"/, `${page} Google Fonts link must use media="print" to avoid render-blocking`);
    assert.match(tag, /\bonload="this\.media='all'"/, `${page} Google Fonts link must switch media to all on load`);

    assert.match(
      html,
      /<noscript>\s*<link\b[^>]*rel="stylesheet"[^>]*fonts\.googleapis\.com\/css2[^>]*>\s*<\/noscript>/i,
      `${page} must provide a <noscript> stylesheet fallback for Google Fonts`,
    );
  }
});

test('homepage hero stage fetches only one high-priority active screenshot and defers inactive variants', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const heroWrap = indexHtml.match(/<div class="hero-stage-img-wrap"[\s\S]*?<button\b[^>]*id="hero-motion-toggle"/)?.[0] ?? '';
  assert.ok(heroWrap.length > 0, 'hero-stage-img-wrap markup not found');

  const withoutNoscript = heroWrap.replace(/<noscript>[\s\S]*?<\/noscript>/gi, '');
  const activeImgs = [...withoutNoscript.matchAll(/<img\b[^>]*>/gi)].map((m) => m[0]);

  const highPriorityImgs = activeImgs.filter((tag) => /\bfetchpriority="high"/.test(tag));
  assert.equal(highPriorityImgs.length, 1, 'hero stage must declare exactly one fetchpriority="high" <img> outside <noscript>');

  const heroActive = highPriorityImgs[0];
  assert.match(heroActive, /\bclass="hero-shot-active"/, 'single high-priority hero image must use .hero-shot-active');
  assert.equal(/\bsrc="/.test(heroActive), false, '.hero-shot-active must not hardcode eager src before theme resolution');
  assert.ok(
    heroActive.includes('data-src-dark="./assets/screenshots/desktop-studio-dark.webp"'),
    '.hero-shot-active missing data-src-dark',
  );
  assert.ok(
    heroActive.includes('data-src-light="./assets/screenshots/desktop-studio-light.webp"'),
    '.hero-shot-active missing data-src-light',
  );
  assert.match(heroActive, /\bwidth="1920"/, '.hero-shot-active missing width="1920"');
  assert.match(heroActive, /\bheight="1200"/, '.hero-shot-active missing height="1200"');

  assert.match(
    heroWrap,
    /<noscript>[\s\S]*?<img\b[^>]*src="\.\/assets\/screenshots\/desktop-studio-dark\.webp"[^>]*>[\s\S]*?<\/noscript>/i,
    'hero stage must include a <noscript> fallback for desktop-studio-dark.webp',
  );

  // Verify initHeroStageSwitcher swaps src on pill clicks and suzaku:themechange
  const createEl = (attrs = {}, dataset = {}) => {
    const map = new Map(Object.entries(attrs));
    const listeners = new Map();
    const classes = new Set();
    return {
      dataset: { ...dataset },
      hidden: Boolean(attrs.hidden),
      textContent: '',
      classList: {
        toggle(name, force) {
          if (force) classes.add(name);
          else classes.delete(name);
        },
        has: (name) => classes.has(name),
      },
      getAttribute: (k) => (map.has(k) ? map.get(k) : null),
      setAttribute: (k, v) => map.set(k, String(v)),
      addEventListener: (type, fn) => {
        if (!listeners.has(type)) listeners.set(type, []);
        listeners.get(type).push(fn);
      },
      dispatch: (type, ev = {}) => {
        for (const fn of listeners.get(type) || []) fn(ev);
      },
    };
  };

  const activeImg = createEl(
    { hidden: true },
    {
      srcDark: './assets/screenshots/desktop-studio-dark.webp',
      altDark: 'Dark alt',
      srcLight: './assets/screenshots/desktop-studio-light.webp',
      altLight: 'Light alt',
    },
  );
  const viewerImg = createEl({ hidden: true });
  const label = createEl();
  const wrap = createEl({}, { shotMode: 'auto' });
  wrap.querySelector = (sel) => {
    if (sel === '.hero-shot-active') return activeImg;
    if (sel === '.hero-shot-override') return viewerImg;
    return null;
  };
  const pillAuto = createEl({ 'data-hero-shot': 'auto', 'aria-pressed': 'true' });
  const pillDark = createEl({ 'data-hero-shot': 'dark', 'aria-pressed': 'false' });
  const pillLight = createEl({ 'data-hero-shot': 'light', 'aria-pressed': 'false' });
  const pillViewer = createEl({ 'data-hero-shot': 'viewer', 'aria-pressed': 'false' });

  const winListeners = new Map();
  const mockWin = {
    addEventListener: (type, fn) => {
      if (!winListeners.has(type)) winListeners.set(type, []);
      winListeners.get(type).push(fn);
    },
    dispatchEvent: (ev) => {
      for (const fn of winListeners.get(ev.type) || []) fn(ev);
    },
  };
  const mockDoc = {
    documentElement: { dataset: { pageTheme: 'dark' } },
    getElementById: (id) => {
      if (id === 'hero-stage-img-wrap') return wrap;
      if (id === 'hero-stage-label') return label;
      return null;
    },
    querySelectorAll: (sel) => (sel === '[data-hero-shot]' ? [pillAuto, pillDark, pillLight, pillViewer] : []),
  };

  initHeroStageSwitcher({ doc: mockDoc, win: mockWin });
  assert.equal(activeImg.getAttribute('src'), './assets/screenshots/desktop-studio-dark.webp');
  assert.equal(activeImg.hidden, false);
  assert.equal(viewerImg.hidden, true);

  // Theme change in auto mode swaps hero image to light
  mockDoc.documentElement.dataset.pageTheme = 'light';
  mockWin.dispatchEvent({ type: 'suzaku:themechange', detail: { theme: 'light' } });
  assert.equal(activeImg.getAttribute('src'), './assets/screenshots/desktop-studio-light.webp');
  assert.equal(activeImg.getAttribute('alt'), 'Light alt');

  // Clicking Dark Studio pins dark mode even if page theme changes
  pillDark.dispatch('click');
  assert.equal(activeImg.getAttribute('src'), './assets/screenshots/desktop-studio-dark.webp');
  assert.equal(pillDark.getAttribute('aria-pressed'), 'true');
  mockWin.dispatchEvent({ type: 'suzaku:themechange', detail: { theme: 'light' } });
  assert.equal(activeImg.getAttribute('src'), './assets/screenshots/desktop-studio-dark.webp');

  // Clicking Lightbox Viewer hides activeImg and reveals lazy viewerImg
  pillViewer.dispatch('click');
  assert.equal(activeImg.hidden, true);
  assert.equal(viewerImg.hidden, false);

  // Returning to Auto Theme resumes tracking active page theme
  pillAuto.dispatch('click');
  assert.equal(viewerImg.hidden, true);
  assert.equal(activeImg.hidden, false);
  assert.equal(activeImg.getAttribute('src'), './assets/screenshots/desktop-studio-light.webp');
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

test('all 24 below-the-fold install badges use lazy loading, async decoding, and explicit dimensions', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const downloadsSection = indexHtml.match(/<section id="downloads"[\s\S]*?<\/section>\s*<\/div>|<section id="downloads"[\s\S]*?<section id="contribute"/)?.[0] ?? '';
  assert.ok(downloadsSection.length > 0, 'downloads section not found');
  const badgeImgs = [...downloadsSection.matchAll(/<img\b[^>]*src="\.\/assets\/install\/[^"]+\.(?:png|svg)"[^>]*>/gi)].map((m) => m[0]);
  assert.equal(badgeImgs.length, 24, `expected 24 below-the-fold install badge <img> elements, found ${badgeImgs.length}`);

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
    assert.match(tag, /\bwidth="(?:164|184)"/, `install badge missing explicit width: ${tag}`);
    const expectedHeight = tag.includes('download-app-store.svg') ? /\bheight="55"/ : /\bheight="56"/;
    assert.match(tag, expectedHeight, `install badge missing expected explicit height: ${tag}`);
  }

  const packageNav = indexHtml.match(/<nav class="package-nav"[\s\S]*?<\/nav>/)?.[0] ?? '';
  const packageImgs = [...packageNav.matchAll(/<img\b[^>]*>/gi)].map((m) => m[0]);
  assert.equal(packageImgs.length, 7, 'expected 7 package manager badges in .package-nav');
  for (const tag of packageImgs) {
    assert.match(tag, /\bwidth="184"/, `package manager badge missing width="184": ${tag}`);
    assert.match(tag, /\bheight="56"/, `package manager badge missing height="56": ${tag}`);
    assert.match(tag, /\bloading="lazy"/, `package manager badge missing loading="lazy": ${tag}`);
    assert.match(tag, /\bdecoding="async"/, `package manager badge missing decoding="async": ${tag}`);
  }
});
