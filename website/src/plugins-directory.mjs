/**
 * Suzaku Community Plugin Directory — Client & Testable Filtering Engine.
 *
 * Pure helpers (search, category filter, sort, deep-link builder, HTML escaping,
 * inline-first catalog boot) are exported for Node.js unit tests; DOM bootstrapping
 * runs only in browsers.
 */

import {
  ALLOWED_CATEGORIES,
  escapeHtml,
  isSafeHttpsUrl,
  isSafeLocalFeedUrl,
  isValidRepoSlug,
  safeGitHubRepoUrl,
} from './plugin-validation.mjs';
import { initSharedSiteChrome } from './site-chrome.mjs';

export {
  escapeHtml,
  isSafeHttpsUrl,
  isSafeLocalFeedUrl,
  isValidRepoSlug,
  safeGitHubRepoUrl,
};

export const CATEGORIES = Object.freeze(['All', ...ALLOWED_CATEGORIES]);

export const SORT_OPTIONS = Object.freeze([
  { id: 'featured', label: 'Featured' },
  { id: 'stars', label: 'Most Stars' },
  { id: 'updated', label: 'Recently Updated' },
  { id: 'az', label: 'A–Z' },
]);

export const DEFAULT_SOURCE_URL =
  'https://fredddi43.github.io/suzaku/plugins-source.json';

export const CAPABILITY_LABELS = Object.freeze({
  ThemeOverride: 'Theme',
  ToolbarAction: 'Toolbar',
  InspectorPanel: 'Inspector',
  ContextMenu: 'Context Menu',
  AutoTagger: 'Auto-Tagger',
  BatchMacro: 'Batch Action',
  CommandHook: 'Script Hook',
  WasmModule: 'WASM',
  DeviceControl: 'Devices',
  RunnerPanel: 'Runner',
});

export const PERMISSION_DESCRIPTIONS = Object.freeze({
  'library:read': 'Read items, folders, and library index metadata',
  'library:write': 'Modify library items or folder assignments',
  'tags:write': 'Create, edit, or apply tags to library items',
  'folders:write': 'Create or reorganize library folders',
  'metadata:read': 'Inspect EXIF, XMP, dimensions, and file metadata',
  'metadata:write': 'Update annotations, captions, or item metadata',
  'export:files': 'Write exported files to a user-chosen destination',
  'clipboard:write': 'Copy palettes, links, or assets to the system clipboard',
  'theme:override': 'Apply custom darkroom or studio UI theme tokens',
  'ui:panel': 'Render a custom inspector or runner panel inside Suzaku',
  'ui:toolbar': 'Add custom buttons to the Suzaku toolbar',
  'network:local': 'Communicate with local loopback services (127.0.0.1)',
  'network:https': 'Send opt-in HTTPS requests to external endpoints',
  'process:exec': 'Invoke an external JSON stdin/stdout script hook',
  'wasm:sandbox': 'Run a fuel- and memory-capped WebAssembly module in sandbox',
});

export const SUBMISSION_TEMPLATE = `{
  "id": "my-awesome-plugin",
  "repo": "your-github-handle/suzaku-my-awesome-plugin",
  "name": "My Awesome Plugin",
  "summary": "Short, clear description of what your plugin adds to Suzaku.",
  "category": "Workflow",
  "tags": ["workflow", "export", "batch"],
  "capabilities": ["ToolbarAction", "BatchMacro"],
  "permissions": ["library:read", "export:files"],
  "author": "Your Name",
  "version": "1.0.0",
  "homepage": "https://github.com/your-github-handle/suzaku-my-awesome-plugin",
  "manifestPath": "plugin.json",
  "license": "MIT"
}`;

export function buildDeepLink(sourceUrl = DEFAULT_SOURCE_URL) {
  const clean = isSafeLocalFeedUrl(sourceUrl) ? sourceUrl.trim() : DEFAULT_SOURCE_URL;
  return `suzaku://add-plugin-source?url=${encodeURIComponent(clean)}`;
}

export function resolveSourceFeedUrl(locationLike = null) {
  if (
    locationLike &&
    (locationLike.protocol === 'https:' || locationLike.protocol === 'http:') &&
    typeof locationLike.href === 'string'
  ) {
    try {
      const candidate = new URL('./plugins-source.json', locationLike.href).toString();
      if (isSafeLocalFeedUrl(candidate)) {
        return candidate;
      }
    } catch {
      return DEFAULT_SOURCE_URL;
    }
  }
  return DEFAULT_SOURCE_URL;
}

export function normalizeCatalog(raw) {
  const plugins = Array.isArray(raw?.plugins)
    ? raw.plugins
        .filter((p) => p && typeof p === 'object' && typeof p.id === 'string')
        .map((p) => ({
          id: p.id,
          name: String(p.name || p.id),
          version: String(p.version || '0.1.0'),
          description: String(p.description || ''),
          author: String(p.author || 'Community'),
          repo: String(p.repo || ''),
          homepage: typeof p.homepage === 'string' ? p.homepage : '',
          category: CATEGORIES.includes(p.category) ? p.category : 'Workflow',
          tags: Array.isArray(p.tags) ? p.tags.map(String) : [],
          capabilities: Array.isArray(p.capabilities) ? p.capabilities.map(String) : [],
          permissions: Array.isArray(p.permissions) ? p.permissions.map(String) : [],
          stars: typeof p.stars === 'number' && Number.isFinite(p.stars) ? p.stars : 0,
          updatedAt: typeof p.updatedAt === 'string' ? p.updatedAt : '',
          manifestUrl: String(p.manifestUrl || p.manifest_url || ''),
          sha256: typeof p.sha256 === 'string' ? p.sha256 : null,
          minSuzakuVersion:
            typeof p.min_suzaku_version === 'string'
              ? p.min_suzaku_version
              : typeof p.minSuzakuVersion === 'string'
                ? p.minSuzakuVersion
                : '',
          license: typeof p.license === 'string' ? p.license : '',
          verified: Boolean(p.verified),
          featured: Boolean(p.featured),
          starterTemplate: Boolean(p.starterTemplate),
        }))
    : [];

  return {
    version: Number(raw?.version) || 1,
    name: String(raw?.name || 'Suzaku Community Registry'),
    description: String(raw?.description || ''),
    homepage: String(raw?.homepage || ''),
    generatedAt: typeof raw?.generatedAt === 'string' ? raw.generatedAt : '',
    plugins,
  };
}

function buildSearchHaystack(plugin) {
  const capLabels = plugin.capabilities.map((c) => CAPABILITY_LABELS[c] || c);
  return [
    plugin.id,
    plugin.name,
    plugin.description,
    plugin.author,
    plugin.repo,
    plugin.category,
    ...plugin.tags,
    ...plugin.capabilities,
    ...capLabels,
    ...plugin.permissions,
  ]
    .join(' ')
    .toLowerCase();
}

export function filterAndSortPlugins(
  plugins,
  { query = '', category = 'All', sort = 'featured' } = {},
) {
  const tokens = String(query || '')
    .trim()
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean);

  const filtered = plugins.filter((plugin) => {
    if (category && category !== 'All' && plugin.category !== category) {
      return false;
    }
    if (tokens.length === 0) return true;
    const haystack = buildSearchHaystack(plugin);
    return tokens.every((tok) => haystack.includes(tok));
  });

  const sorted = [...filtered];
  sorted.sort((a, b) => {
    switch (sort) {
      case 'stars': {
        if (b.stars !== a.stars) return b.stars - a.stars;
        if (a.featured !== b.featured) return a.featured ? -1 : 1;
        return a.name.localeCompare(b.name);
      }
      case 'updated': {
        const ta = Date.parse(a.updatedAt || '') || 0;
        const tb = Date.parse(b.updatedAt || '') || 0;
        if (tb !== ta) return tb - ta;
        return a.name.localeCompare(b.name);
      }
      case 'az':
        return a.name.localeCompare(b.name);
      case 'featured':
      default: {
        if (a.featured !== b.featured) return a.featured ? -1 : 1;
        if (a.verified !== b.verified) return a.verified ? -1 : 1;
        if (b.stars !== a.stars) return b.stars - a.stars;
        return a.name.localeCompare(b.name);
      }
    }
  });

  return sorted;
}

export function getCategoryCounts(plugins, query = '') {
  const counts = Object.fromEntries(CATEGORIES.map((c) => [c, 0]));
  const matchingQuery = filterAndSortPlugins(plugins, { query, category: 'All', sort: 'az' });
  counts.All = matchingQuery.length;
  for (const plugin of matchingQuery) {
    if (counts[plugin.category] !== undefined) {
      counts[plugin.category] += 1;
    }
  }
  return counts;
}

export function formatShortDate(iso) {
  if (!iso) return '—';
  const ms = Date.parse(iso);
  if (Number.isNaN(ms)) return '—';
  return new Date(ms).toISOString().slice(0, 10);
}

function categoryBadgeClass(category) {
  switch (category) {
    case 'AI & Tagging':
      return 'badge-cat-ai';
    case 'Media & Formats':
      return 'badge-cat-media';
    case 'Workflow':
      return 'badge-cat-workflow';
    case 'Themes & UI':
      return 'badge-cat-themes';
    case 'Integrations':
      return 'badge-cat-integrations';
    default:
      return 'badge-cat-workflow';
  }
}

export function renderPluginCardHtml(plugin) {
  const catCls = categoryBadgeClass(plugin.category);
  const repoUrl = safeGitHubRepoUrl(plugin.repo);
  const capsHtml = plugin.capabilities
    .slice(0, 4)
    .map((c) => `<li class="cap-pill">${escapeHtml(CAPABILITY_LABELS[c] || c)}</li>`)
    .join('');
  const permsPreview = plugin.permissions.slice(0, 3);
  const extraPerms = plugin.permissions.length - permsPreview.length;
  const permsHtml =
    permsPreview
      .map((p) => `<li class="perm-pill">${escapeHtml(p)}</li>`)
      .join('') +
    (extraPerms > 0 ? `<li class="perm-pill">+${extraPerms}</li>` : '');

  return `
    <article class="plugin-card glass-card" data-plugin-card="${escapeHtml(plugin.id)}">
      <div class="plugin-card-top">
        <div class="badge-row">
          <span class="badge ${catCls}">${escapeHtml(plugin.category)}</span>
          ${plugin.starterTemplate ? '<span class="badge badge-starter">Official Starter</span>' : plugin.verified ? '<span class="badge badge-verified">Verified</span>' : ''}
        </div>
        <span class="version-tag">v${escapeHtml(plugin.version)}</span>
      </div>

      <h3 class="plugin-title">
        <button
          type="button"
          class="plugin-title-btn"
          data-plugin-id="${escapeHtml(plugin.id)}"
          aria-label="Inspect ${escapeHtml(plugin.name)} plugin details"
        >${escapeHtml(plugin.name)}</button>
      </h3>
      <p class="plugin-desc">${escapeHtml(plugin.description)}</p>

      <ul class="pill-list" aria-label="Capabilities">
        ${capsHtml}
      </ul>

      ${
        permsHtml
          ? `<ul class="pill-list" aria-label="Permissions">${permsHtml}</ul>`
          : ''
      }

      <div class="plugin-card-footer">
        <div class="plugin-author-meta">
          <span class="plugin-author-name">${escapeHtml(plugin.author)}</span>
          ${
            repoUrl
              ? `<a class="plugin-repo-link" href="${escapeHtml(repoUrl)}" target="_blank" rel="noopener noreferrer" data-stop-card="1">${escapeHtml(plugin.repo)}</a>`
              : ''
          }
        </div>
        <div class="plugin-card-stats">
          <span class="star-count" title="GitHub stars">
            <svg width="13" height="13" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M12 2.5l2.9 6 6.6.9-4.8 4.6 1.2 6.5L12 17.3 6.1 20.5l1.2-6.5-4.8-4.6 6.6-.9L12 2.5z"/></svg>
            <span>${escapeHtml(plugin.stars)}</span>
          </span>
          <span>${escapeHtml(formatShortDate(plugin.updatedAt))}</span>
        </div>
      </div>
    </article>
  `;
}

export function readEmbeddedFallbackCatalog(doc = typeof document !== 'undefined' ? document : null) {
  if (!doc || typeof doc.getElementById !== 'function') return null;
  const el = doc.getElementById('plugins-source-fallback');
  if (!el) return null;
  try {
    return JSON.parse(el.textContent || '{}');
  } catch {
    return null;
  }
}

/**
 * Loads the plugin catalog immediately from the inline embedded JSON snapshot
 * (zero network delay, zero duplicate fetch), only falling back to fetching
 * `./plugins-source.json` if the inline payload is absent or empty.
 */
export async function loadCatalog({
  doc = typeof document !== 'undefined' ? document : null,
  fetchImpl = typeof fetch === 'function' ? fetch : null,
  protocol = typeof window !== 'undefined' ? window.location.protocol : 'https:',
} = {}) {
  const inlineRaw = readEmbeddedFallbackCatalog(doc);
  const inlineCatalog = normalizeCatalog(inlineRaw);
  if (inlineCatalog.plugins.length > 0) {
    return inlineCatalog;
  }

  if (protocol !== 'file:' && typeof fetchImpl === 'function') {
    try {
      const res = await fetchImpl('./plugins-source.json', { cache: 'no-store' });
      if (res.ok) {
        const json = await res.json();
        return normalizeCatalog(json);
      }
    } catch {
      // Fall back cleanly to empty normalized catalog
    }
  }

  return inlineCatalog;
}

function isEditableElement(el) {
  if (!el) return false;
  const tag = el.tagName;
  if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return true;
  return Boolean(el.isContentEditable);
}

function getFocusableElements(container) {
  if (!container || typeof container.querySelectorAll !== 'function') return [];
  const selector = [
    'a[href]',
    'button:not([disabled])',
    'input:not([disabled])',
    'select:not([disabled])',
    'textarea:not([disabled])',
    '[tabindex]:not([tabindex="-1"])',
  ].join(', ');
  return Array.from(container.querySelectorAll(selector)).filter((el) => {
    if (el.hidden) return false;
    if (typeof el.getAttribute === 'function' && el.getAttribute('aria-hidden') === 'true') {
      return false;
    }
    return true;
  });
}

export async function initPluginDirectory() {
  const gridEl = document.getElementById('plugin-grid');
  if (!gridEl) return;

  initSharedSiteChrome();

  function syncCurrentLocation() {
    const current = window.location.hash === '#submit' ? '#submit' : '#directory';
    for (const link of document.querySelectorAll(':is(.nav-links, .mobile-nav-drawer) > a:is([href="#directory"], [href="#submit"])')) {
      const active = link.getAttribute('href') === current;
      link.classList.toggle('is-active', active);
      if (active) link.setAttribute('aria-current', 'location');
      else link.removeAttribute('aria-current');
    }
  }
  syncCurrentLocation();
  window.addEventListener('hashchange', syncCurrentLocation);

  const searchInput = document.getElementById('plugin-search');
  const searchClearBtn = document.getElementById('plugin-search-clear');
  const sortSelect = document.getElementById('plugin-sort');
  const shortcutsToggleBtn = document.getElementById('shortcuts-toggle');
  const categoryBar = document.getElementById('category-pills');
  const resultsSummary = document.getElementById('results-summary');
  const statusRegion = document.getElementById('directory-status');
  const resetBtn = document.getElementById('results-reset');
  const emptyState = document.getElementById('empty-state');
  const emptyResetBtn = document.getElementById('empty-reset-btn');

  const sourceUrlEl = document.getElementById('source-feed-url');
  const copySourceHeroBtn = document.getElementById('copy-source-hero');
  const openInSuzakuHeroLink = document.getElementById('open-in-suzaku-hero');

  const statTotalEl = document.getElementById('stat-total');
  const statCategoriesEl = document.getElementById('stat-categories');
  const statVerifiedEl = document.getElementById('stat-verified');
  const statSyncedEl = document.getElementById('stat-synced');

  const templateCodeEl = document.getElementById('submission-template-code');
  const copyTemplateBtn = document.getElementById('copy-template-btn');

  const modalBackdrop = document.getElementById('plugin-modal');
  const modalBody = document.getElementById('plugin-modal-body');

  const sourceUrl = resolveSourceFeedUrl(window.location);
  const deepLink = buildDeepLink(sourceUrl);

  function announceStatus(message) {
    if (!statusRegion) return;
    statusRegion.textContent = '';
    statusRegion.textContent = message;
  }

  async function copyTextToClipboard(text, buttonEl, defaultLabel, announceLabel) {
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        await navigator.clipboard.writeText(text);
      } else {
        const ta = document.createElement('textarea');
        ta.value = text;
        ta.setAttribute('readonly', '');
        ta.style.position = 'fixed';
        ta.style.opacity = '0';
        document.body.appendChild(ta);
        ta.select();
        document.execCommand('copy');
        ta.remove();
      }
      if (buttonEl) {
        buttonEl.classList.add('is-copied');
        const span = buttonEl.querySelector('[data-copy-label]') || buttonEl;
        span.textContent = 'Copied!';
        window.setTimeout(() => {
          buttonEl.classList.remove('is-copied');
          span.textContent = defaultLabel;
        }, 1800);
      }
      announceStatus(announceLabel || `Copied ${defaultLabel} to clipboard.`);
    } catch {
      // Graceful no-op if clipboard is blocked
    }
  }

  if (sourceUrlEl) sourceUrlEl.textContent = sourceUrl;
  if (openInSuzakuHeroLink) openInSuzakuHeroLink.href = deepLink;
  if (copySourceHeroBtn) {
    copySourceHeroBtn.addEventListener('click', () =>
      copyTextToClipboard(
        sourceUrl,
        copySourceHeroBtn,
        'Copy Source JSON URL',
        'Copied Source JSON URL to clipboard.',
      ),
    );
  }
  if (templateCodeEl) templateCodeEl.textContent = SUBMISSION_TEMPLATE;
  if (copyTemplateBtn) {
    copyTemplateBtn.addEventListener('click', () =>
      copyTextToClipboard(
        SUBMISSION_TEMPLATE,
        copyTemplateBtn,
        'Copy JSON Template',
        'Copied plugin submission JSON template to clipboard.',
      ),
    );
  }

  // Boot synchronously from inline catalog if available, falling back to fetch only if absent
  const inlineRaw = readEmbeddedFallbackCatalog(document);
  const inlineCatalog = normalizeCatalog(inlineRaw);
  const catalog = inlineCatalog.plugins.length > 0 ? inlineCatalog : await loadCatalog();

  const state = {
    query: '',
    category: 'All',
    sort: 'featured',
    selectedId: null,
    shortcutsEnabled: true,
  };
  let lastFocusedTrigger = null;

  // Populate hero stats
  if (statTotalEl) statTotalEl.textContent = String(catalog.plugins.length);
  if (statCategoriesEl) {
    const activeCats = new Set(catalog.plugins.map((p) => p.category));
    statCategoriesEl.textContent = String(activeCats.size);
  }
  if (statVerifiedEl) {
    const verifiedCount = catalog.plugins.filter((p) => p.verified || p.starterTemplate).length;
    statVerifiedEl.textContent = String(verifiedCount);
  }
  if (statSyncedEl) {
    statSyncedEl.textContent = formatShortDate(catalog.generatedAt);
  }

  // Build category pill buttons once, then update attributes & counts in place so focus never drops
  const categoryPillMap = new Map();
  function ensureCategoryPills() {
    if (!categoryBar || categoryPillMap.size > 0) return;
    categoryBar.innerHTML = '';
    for (const cat of CATEGORIES) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'cat-pill';
      btn.setAttribute('data-category', cat);
      btn.setAttribute('aria-pressed', 'false');

      const labelSpan = document.createElement('span');
      labelSpan.textContent = cat;
      const countSpan = document.createElement('span');
      countSpan.className = 'cat-count';
      countSpan.textContent = '0';

      btn.appendChild(labelSpan);
      btn.appendChild(countSpan);
      categoryBar.appendChild(btn);
      categoryPillMap.set(cat, { btn, countSpan });
    }
  }

  function updateCategoryPills() {
    ensureCategoryPills();
    if (!categoryBar) return;
    const counts = getCategoryCounts(catalog.plugins, state.query);
    for (const cat of CATEGORIES) {
      const entry = categoryPillMap.get(cat);
      if (!entry) continue;
      const active = state.category === cat;
      entry.btn.classList.toggle('is-active', active);
      entry.btn.setAttribute('aria-pressed', active ? 'true' : 'false');
      entry.countSpan.textContent = String(counts[cat] ?? 0);
    }
  }

  function updateShortcutsUi() {
    if (!shortcutsToggleBtn) return;
    shortcutsToggleBtn.setAttribute('aria-pressed', String(state.shortcutsEnabled));
    shortcutsToggleBtn.textContent = 'Single-key shortcuts';
    if (searchInput) {
      searchInput.placeholder = state.shortcutsEnabled
        ? 'Search by name, tag, author, capability, or permission… (Press /)'
        : 'Search by name, tag, author, capability, or permission…';
    }
  }

  function render({ announce = false } = {}) {
    updateCategoryPills();
    const visible = filterAndSortPlugins(catalog.plugins, state);

    if (searchClearBtn) {
      searchClearBtn.hidden = state.query.length === 0;
    }

    const isFiltered = state.query.trim().length > 0 || state.category !== 'All';
    if (resetBtn) resetBtn.hidden = !isFiltered;

    const summaryText =
      visible.length === 0
        ? 'No matching plugins found.'
        : isFiltered
          ? `Showing ${visible.length} of ${catalog.plugins.length} plugins`
          : `${catalog.plugins.length} community & starter plugins indexed`;

    if (resultsSummary) {
      resultsSummary.textContent = summaryText;
    }
    if (announce) {
      announceStatus(summaryText);
    }

    if (visible.length === 0) {
      gridEl.innerHTML = '';
      if (emptyState) emptyState.hidden = false;
    } else {
      if (emptyState) emptyState.hidden = true;
      gridEl.innerHTML = visible.map(renderPluginCardHtml).join('');
    }
  }

  function closeModal({ restoreFocus = true } = {}) {
    if (!modalBackdrop) return;
    const closedId = state.selectedId;
    modalBackdrop.hidden = true;
    document.body.classList.remove('modal-open');
    state.selectedId = null;

    if (restoreFocus) {
      if (lastFocusedTrigger && lastFocusedTrigger.isConnected && typeof lastFocusedTrigger.focus === 'function') {
        lastFocusedTrigger.focus();
      } else if (closedId) {
        const escapedId =
          typeof CSS !== 'undefined' && typeof CSS.escape === 'function'
            ? CSS.escape(closedId)
            : String(closedId).replace(/["\\]/g, '\\$&');
        const fallbackBtn = gridEl.querySelector(`[data-plugin-id="${escapedId}"]`);
        if (fallbackBtn && typeof fallbackBtn.focus === 'function') {
          fallbackBtn.focus();
        }
      }
    }
    lastFocusedTrigger = null;
  }

  function openModal(pluginId, triggerEl = null) {
    const plugin = catalog.plugins.find((p) => p.id === pluginId);
    if (!plugin || !modalBackdrop || !modalBody) return;
    lastFocusedTrigger = triggerEl || document.activeElement;
    state.selectedId = plugin.id;

    const catCls = categoryBadgeClass(plugin.category);
    const repoUrl = safeGitHubRepoUrl(plugin.repo);
    const homepageUrl = isSafeHttpsUrl(plugin.homepage) ? plugin.homepage : repoUrl;
    const manifestUrl = isSafeHttpsUrl(plugin.manifestUrl) ? plugin.manifestUrl : '';

    const capsHtml = plugin.capabilities
      .map((c) => `<li class="cap-pill">${escapeHtml(CAPABILITY_LABELS[c] || c)}</li>`)
      .join('');

    const permsAuditHtml =
      plugin.permissions.length > 0
        ? plugin.permissions
            .map(
              (perm) => `
                <li class="perm-audit-item">
                  <span class="perm-pill">${escapeHtml(perm)}</span>
                  <span>${escapeHtml(PERMISSION_DESCRIPTIONS[perm] || 'Plugin-declared permission')}</span>
                </li>
              `,
            )
            .join('')
        : '<li class="perm-audit-item">No elevated permissions requested.</li>';

    const tagsHtml = plugin.tags
      .map(
        (tag) =>
          `<li><button type="button" class="tag-chip-btn" data-filter-tag="${escapeHtml(tag)}">#${escapeHtml(tag)}</button></li>`,
      )
      .join('');

    modalBody.innerHTML = `
      <div class="modal-header">
        <div>
          <div class="badge-row">
            <span class="badge ${catCls}">${escapeHtml(plugin.category)}</span>
            ${plugin.starterTemplate ? '<span class="badge badge-starter">Official Starter</span>' : ''}
            ${plugin.verified ? '<span class="badge badge-verified">Verified</span>' : ''}
            <span class="version-tag">v${escapeHtml(plugin.version)}</span>
            ${plugin.license ? `<span class="version-tag">${escapeHtml(plugin.license)}</span>` : ''}
          </div>
          <h2 id="modal-plugin-title" class="modal-title">${escapeHtml(plugin.name)}</h2>
          <div class="modal-meta-row">
            <span>By <strong>${escapeHtml(plugin.author)}</strong></span>
            ${
              repoUrl
                ? `<a href="${escapeHtml(repoUrl)}" target="_blank" rel="noopener noreferrer">${escapeHtml(plugin.repo)}</a>`
                : ''
            }
            <span>★ ${escapeHtml(plugin.stars)}</span>
            <span>Updated ${escapeHtml(formatShortDate(plugin.updatedAt))}</span>
          </div>
        </div>
        <button type="button" class="modal-close-btn" data-modal-close="1" aria-label="Close plugin details">
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" aria-hidden="true"><path d="M18 6L6 18M6 6l12 12" stroke-linecap="round"/></svg>
        </button>
      </div>

      <p id="modal-plugin-desc" class="modal-description">${escapeHtml(plugin.description)}</p>

      <div class="modal-panel">
        <h3>Install via Suzaku Plugin Store</h3>
        <div class="modal-install-actions">
          <a class="btn btn-primary btn-sm" href="${escapeHtml(deepLink)}">
            Add Source in Suzaku
          </a>
          <button type="button" class="btn btn-glass btn-sm" id="modal-copy-source">
            <span data-copy-label>Copy Source JSON URL</span>
          </button>
          ${
            manifestUrl
              ? `<button type="button" class="btn btn-outline btn-sm" id="modal-copy-manifest"><span data-copy-label>Copy Manifest URL</span></button>`
              : ''
          }
          ${
            homepageUrl && isSafeHttpsUrl(homepageUrl)
              ? `<a class="btn btn-ghost btn-sm" href="${escapeHtml(homepageUrl)}" target="_blank" rel="noopener noreferrer">Open Repo ↗</a>`
              : ''
          }
        </div>
        <ol class="modal-install-steps">
          <li>Open Suzaku Desktop → <strong>Settings → Plugins → Plugin Sources</strong>.</li>
          <li>Paste the Community Registry source URL (or click <em>Add Source in Suzaku</em>).</li>
          <li>Review capabilities &amp; permissions for <code>${escapeHtml(plugin.id)}</code> and click <strong>Install</strong> — Suzaku never auto-installs plugins when adding a source.</li>
        </ol>
      </div>

      <div class="modal-panel">
        <h3>Manifest &amp; Integrity</h3>
        <dl class="manifest-kv">
          <dt>Plugin ID</dt>
          <dd><code>${escapeHtml(plugin.id)}</code></dd>
          <dt>Manifest URL</dt>
          <dd>${manifestUrl ? `<a href="${escapeHtml(manifestUrl)}" target="_blank" rel="noopener noreferrer">${escapeHtml(manifestUrl)}</a>` : '—'}</dd>
          <dt>SHA-256</dt>
          <dd>${plugin.sha256 ? `<code>${escapeHtml(plugin.sha256)}</code>` : 'Computed automatically on next GitHub Actions sync'}</dd>
          ${plugin.minSuzakuVersion ? `<dt>Min Suzaku</dt><dd><code>>= ${escapeHtml(plugin.minSuzakuVersion)}</code></dd>` : ''}
        </dl>
      </div>

      <div class="modal-panel">
        <h3>Capabilities &amp; Permissions Audit</h3>
        <ul class="pill-list" aria-label="Capabilities">${capsHtml}</ul>
        <ul class="perm-audit-list">${permsAuditHtml}</ul>
      </div>

      ${
        tagsHtml
          ? `<div class="modal-panel"><h3>Tags</h3><ul class="pill-list" aria-label="Tags">${tagsHtml}</ul></div>`
          : ''
      }
    `;

    modalBackdrop.hidden = false;
    document.body.classList.add('modal-open');

    const copySourceBtn = document.getElementById('modal-copy-source');
    if (copySourceBtn) {
      copySourceBtn.addEventListener('click', () =>
        copyTextToClipboard(
          sourceUrl,
          copySourceBtn,
          'Copy Source JSON URL',
          'Copied Source JSON URL to clipboard.',
        ),
      );
    }
    const copyManifestBtn = document.getElementById('modal-copy-manifest');
    if (copyManifestBtn && manifestUrl) {
      copyManifestBtn.addEventListener('click', () =>
        copyTextToClipboard(
          manifestUrl,
          copyManifestBtn,
          'Copy Manifest URL',
          'Copied Manifest URL to clipboard.',
        ),
      );
    }

    const closeBtn = modalBody.querySelector('[data-modal-close]');
    if (closeBtn) closeBtn.focus();
  }

  function resetFilters() {
    state.query = '';
    state.category = 'All';
    if (searchInput) searchInput.value = '';
    render({ announce: true });
  }

  if (searchInput) {
    searchInput.addEventListener('input', (ev) => {
      state.query = ev.target.value;
      render({ announce: true });
    });
  }
  if (searchClearBtn) {
    searchClearBtn.addEventListener('click', () => {
      state.query = '';
      if (searchInput) {
        searchInput.value = '';
        searchInput.focus();
      }
      render({ announce: true });
    });
  }
  if (sortSelect) {
    sortSelect.addEventListener('change', (ev) => {
      state.sort = ev.target.value;
      render({ announce: true });
    });
  }
  if (shortcutsToggleBtn) {
    shortcutsToggleBtn.addEventListener('click', () => {
      state.shortcutsEnabled = !state.shortcutsEnabled;
      updateShortcutsUi();
      announceStatus(
        state.shortcutsEnabled
          ? 'Single-key keyboard shortcuts enabled.'
          : 'Single-key keyboard shortcuts disabled.',
      );
    });
  }
  if (categoryBar) {
    categoryBar.addEventListener('click', (ev) => {
      const btn = ev.target.closest('[data-category]');
      if (!btn) return;
      state.category = btn.getAttribute('data-category') || 'All';
      render({ announce: true });
    });
  }
  if (resetBtn) resetBtn.addEventListener('click', resetFilters);
  if (emptyResetBtn) emptyResetBtn.addEventListener('click', resetFilters);

  gridEl.addEventListener('click', (ev) => {
    if (ev.target.closest('[data-stop-card]')) return;
    const btn = ev.target.closest('[data-plugin-id]');
    if (!btn) return;
    openModal(btn.getAttribute('data-plugin-id'), btn);
  });

  if (modalBackdrop) {
    modalBackdrop.addEventListener('click', (ev) => {
      if (ev.target === modalBackdrop || ev.target.closest('[data-modal-close]')) {
        closeModal();
        return;
      }
      const tagBtn = ev.target.closest('[data-filter-tag]');
      if (tagBtn) {
        const tag = tagBtn.getAttribute('data-filter-tag') || '';
        state.query = tag;
        state.category = 'All';
        if (searchInput) searchInput.value = tag;
        closeModal({ restoreFocus: false });
        render({ announce: true });
        if (searchInput) searchInput.focus();
      }
    });
  }

  document.addEventListener('keydown', (ev) => {
    if (state.selectedId && modalBody && ev.key === 'Tab') {
      const focusables = getFocusableElements(modalBody);
      if (focusables.length === 0) return;
      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      if (ev.shiftKey) {
        if (document.activeElement === first || !modalBody.contains(document.activeElement)) {
          ev.preventDefault();
          last.focus();
        }
      } else if (document.activeElement === last || !modalBody.contains(document.activeElement)) {
        ev.preventDefault();
        first.focus();
      }
      return;
    }

    if (ev.key === 'Escape' && state.selectedId) {
      closeModal();
      return;
    }

    if (
      state.shortcutsEnabled &&
      ev.key === '/' &&
      !ev.ctrlKey &&
      !ev.metaKey &&
      !ev.altKey &&
      !state.selectedId &&
      searchInput &&
      document.activeElement !== searchInput &&
      !isEditableElement(document.activeElement)
    ) {
      ev.preventDefault();
      searchInput.focus();
    }
  });

  updateShortcutsUi();
  render({ announce: false });
}

if (typeof document !== 'undefined') {
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', () => {
      void initPluginDirectory();
    });
  } else {
    void initPluginDirectory();
  }
}
