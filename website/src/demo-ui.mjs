/**
 * Interactive Suzaku Desktop Studio Demo UI
 * Modeled faithfully after desktop-studio-dark.png, desktop-studio-light.png,
 * and desktop-studio-viewer.png with full keyboard, ARIA, and focus preservation.
 */

import { VAULT_FOLDER_ID } from './catalog.mjs';
import {
  createDemoEngine,
  formatFileSize,
  formatTimecode,
  videoAdvanceTime,
  videoClearAB,
  videoSetPointA,
  videoSetPointB,
  videoStepFrame,
  videoToggleLoopAB,
} from './demo-engine.mjs';
import { getItemArtDataUrl } from './media-art.mjs';
import { escapeHtml } from './plugin-validation.mjs';

const QUICK_PALETTE_SWATCHES = [
  { hex: '#d84827', label: 'Terracotta' },
  { hex: '#df9b37', label: 'Amber Gold' },
  { hex: '#888672', label: 'Warm Cedar' },
  { hex: '#3b5355', label: 'Indigo Slate' },
  { hex: '#8f8f91', label: 'Graphite' },
];

export function isEditableTarget(el) {
  if (!el) return false;
  const tag = el.tagName;
  if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return true;
  return Boolean(el.isContentEditable);
}

export function isInteractiveSpaceTarget(el) {
  if (!el) return false;
  const tag = el.tagName;
  if (tag === 'BUTTON' || tag === 'A' || tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA') {
    return true;
  }
  const role = typeof el.getAttribute === 'function' ? el.getAttribute('role') : null;
  if (role === 'button' || role === 'slider' || role === 'tab' || role === 'checkbox') return true;
  if (typeof el.hasAttribute === 'function' && el.hasAttribute('data-item-id')) return true;
  return false;
}

export function computeElementFocusKey(el) {
  if (!el) return null;
  if (el.id) return { type: 'id', value: el.id };
  const fk = typeof el.getAttribute === 'function' ? el.getAttribute('data-focus-key') : null;
  if (fk) return { type: 'focus-key', value: fk };
  const cmd = typeof el.getAttribute === 'function' ? el.getAttribute('data-cmd') : null;
  if (cmd) return { type: 'selector', value: `[data-cmd="${cmd}"]` };
  return null;
}

export function captureFocusState(mountEl, activeEl = typeof document !== 'undefined' ? document.activeElement : null) {
  if (!mountEl || !activeEl || (typeof mountEl.contains === 'function' && !mountEl.contains(activeEl))) {
    return null;
  }
  const key = computeElementFocusKey(activeEl);
  if (!key) return null;
  const selection =
    activeEl.tagName === 'INPUT' || activeEl.tagName === 'TEXTAREA'
      ? { start: activeEl.selectionStart ?? null, end: activeEl.selectionEnd ?? null }
      : null;
  return { key, selection };
}

export function restoreFocusState(mountEl, snapshot) {
  if (!mountEl || !snapshot?.key || typeof mountEl.querySelector !== 'function') return false;
  const { type, value } = snapshot.key;
  let target = null;
  if (type === 'id') target = mountEl.querySelector(`#${value}`);
  else if (type === 'focus-key') target = mountEl.querySelector(`[data-focus-key="${value}"]`);
  else if (type === 'selector') target = mountEl.querySelector(value);
  if (!target || typeof target.focus !== 'function') return false;
  target.focus({ preventScroll: true });
  if (
    snapshot.selection &&
    snapshot.selection.start !== null &&
    typeof target.setSelectionRange === 'function'
  ) {
    try {
      target.setSelectionRange(snapshot.selection.start, snapshot.selection.end);
    } catch {
      // Ignore input types that do not support selection ranges
    }
  }
  return true;
}

function getItemMediaUrl(item) {
  if (item.imageSrc) return item.imageSrc;
  return getItemArtDataUrl(item);
}

function activeViewTitle(engine) {
  const { activeView, folders, smartFolders } = engine.state;
  if (activeView === 'all') return 'All Items';
  if (activeView === 'recent') return 'Recent';
  if (activeView === 'unsorted') return 'Unsorted';
  if (activeView === 'favorites') return 'Favorites';
  if (activeView === 'untagged') return 'Untagged';
  if (activeView === 'trash') return 'Trash';
  if (activeView === 'moodboard') return engine.state.moodboard.name;
  if (activeView.startsWith('folder:')) {
    const f = folders.find((x) => x.id === activeView.slice(7));
    return f ? f.name : 'Folder';
  }
  if (activeView.startsWith('smart:')) {
    const s = smartFolders.find((x) => x.id === activeView.slice(6));
    return s ? s.name : 'Smart Folder';
  }
  if (activeView.startsWith('tag:')) return `#${activeView.slice(4)}`;
  return 'All Items';
}

export function mountSuzakuDemo(mountEl, { onToast = () => {}, getViewportWidth = null } = {}) {
  const engine = createDemoEngine();
  const state = engine.state;

  function isNarrowDrawerViewport() {
    if (typeof getViewportWidth === 'function') return getViewportWidth() <= 1080;
    return typeof window !== 'undefined' && typeof window.innerWidth === 'number' && window.innerWidth <= 1080;
  }

  // Match initial page theme if running in browser
  if (typeof document !== 'undefined' && document.documentElement?.dataset?.pageTheme) {
    state.theme = document.documentElement.dataset.pageTheme === 'light' ? 'light' : 'dark';
  }
  // On mobile & tablet viewports matching @media (max-width: 1080px), start with Inspector closed so the gallery is immediately visible
  if (isNarrowDrawerViewport()) {
    state.inspectorOpen = false;
  }

  let activeModal = null; // null | 'vault' | 'smart-folder' | 'shortcuts'
  let vaultError = '';
  let videoTimer = null;
  let draggingCard = null;
  let themeUserOverridden = false;

  function notify(msg) {
    if (typeof onToast === 'function') onToast(msg);
  }

  function renderSidebar(counts) {
    const iconSrc =
      state.theme === 'light'
        ? './assets/suzaku-icon-light-64.png'
        : './assets/suzaku-icon-dark-64.png';

    const folderQuery = state.folderFilterText.trim().toLowerCase();
    const visibleFolders = state.folders.filter(
      (f) => !folderQuery || f.name.toLowerCase().includes(folderQuery),
    );

    const navBtn = (viewKey, label, count = null, extra = '') => {
      const active = state.activeView === viewKey ? 'is-active' : '';
      return `
        <button type="button" class="d-nav-item ${active}" data-view="${escapeHtml(viewKey)}" data-focus-key="nav:${escapeHtml(viewKey)}">
          <span class="d-nav-item-label">${extra}${escapeHtml(label)}</span>
          ${count !== null ? `<span class="d-nav-count">${count}</span>` : ''}
        </button>
      `;
    };

    return `
      <aside class="d-sidebar" aria-label="Library navigation">
        <div class="d-sidebar-mobile-head">
          <span class="d-lib-brand">
            <img src="${iconSrc}" alt="" width="18" height="18">
            <span>Folders &amp; Views</span>
          </span>
          <button type="button" class="d-icon-btn bordered" data-cmd="close-drawers" aria-label="Close folders menu">×</button>
        </div>
        <div class="d-sidebar-top">
          <button type="button" class="d-jump-box" data-cmd="focus-search">
            <span>Search or jump…</span>
            <kbd>Ctrl K</kbd>
          </button>
          <div class="d-sidebar-actions">
            <button type="button" class="d-side-pill-btn" data-cmd="demo-import">↓ Import</button>
            <a class="d-side-pill-btn" href="./plugins.html">❖ Plugins 3</a>
          </div>
        </div>

        <div class="d-nav-scroll">
          ${navBtn('all', 'All', counts.all)}
          ${navBtn('recent', 'Recent', counts.recent)}
          ${navBtn('unsorted', 'Unsorted', counts.unsorted > 0 ? counts.unsorted : null)}
          ${navBtn('favorites', 'Favorites', counts.favorites > 0 ? counts.favorites : null)}

          <div class="d-nav-group-label"><span>Library</span></div>
          ${navBtn('all-tags', 'All Tags', counts.totalTagRefs)}
          ${navBtn('untagged', 'Untagged', counts.untagged)}
          ${navBtn('trash', 'Trash', 0)}

          <div class="d-nav-group-label">
            <span>Smart Folders</span>
            <button type="button" class="d-icon-btn" style="height:20px;min-width:20px;padding:0;" data-cmd="open-smart-folder" aria-label="New Smart Folder">+</button>
          </div>
          ${state.smartFolders
            .map((sf) => navBtn(`smart:${sf.id}`, sf.name, counts.smartFolders[sf.id] ?? 0))
            .join('')}

          <div class="d-nav-group-label"><span>Boards</span></div>
          ${navBtn('moodboard', state.moodboard.name, counts.moodboard)}

          <div class="d-nav-group-label">
            <span>Folders</span>
            <span>${state.folders.length}</span>
          </div>
          ${visibleFolders
            .map((f) => {
              const lockPrefix = f.locked ? (state.vaultUnlocked ? '🔓 ' : '🔒 ') : '';
              return navBtn(`folder:${f.id}`, `${lockPrefix}${f.name}`, counts.folders[f.id] ?? 0);
            })
            .join('')}
        </div>

        <div class="d-sidebar-foot">
          <span class="d-lib-brand">
            <img src="${iconSrc}" alt="" width="18" height="18">
            <span>Studio.library</span>
          </span>
          <button type="button" class="d-icon-btn" data-cmd="${state.vaultUnlocked ? 'lock-vault' : 'open-vault'}" aria-label="${state.vaultUnlocked ? 'Lock Client Vault' : 'Unlock Client Vault'}">
            ${state.vaultUnlocked ? '🔓' : '🔒'}
          </button>
        </div>
      </aside>
    `;
  }

  function renderFilterStrip() {
    if (!state.filterStripOpen) return '';
    return `
      <div class="d-filter-strip" role="region" aria-label="Filter bar">
        <div class="d-filter-chips">
          <div class="d-color-swatches" role="group" aria-label="OKLab color filter">
            ${QUICK_PALETTE_SWATCHES.map(
              (s) => `
                <button
                  type="button"
                  class="d-swatch-btn ${state.colorFilter === s.hex ? 'is-active' : ''}"
                  style="background:${s.hex}"
                  data-color="${s.hex}"
                  aria-label="Filter by ${s.label} color"
                  aria-pressed="${state.colorFilter === s.hex}"
                  title="OKLab Color: ${s.label}"
                ></button>
              `,
            ).join('')}
          </div>

          <button type="button" class="d-filter-chip ${state.orientation === 'portrait' ? 'is-active' : ''}" data-cycle-orient="1" aria-pressed="${state.orientation !== 'all'}">
            Shape: ${state.orientation === 'all' ? 'All' : state.orientation}
          </button>

          <button type="button" class="d-filter-chip ${state.minRating > 0 ? 'is-active' : ''}" data-cycle-rating="1" aria-pressed="${state.minRating > 0}">
            Rating: ${state.minRating > 0 ? `${state.minRating}★+` : 'Any'}
          </button>

          <button type="button" class="d-filter-chip ${state.mediaKind !== 'all' ? 'is-active' : ''}" data-cycle-kind="1" aria-pressed="${state.mediaKind !== 'all'}">
            Types: ${state.mediaKind === 'all' ? 'All' : state.mediaKind}
          </button>

          <button type="button" class="d-filter-chip ${state.unseenOnly ? 'is-active' : ''}" data-cmd="toggle-unseen" aria-pressed="${state.unseenOnly}">
            • Unseen
          </button>

          <button type="button" class="d-filter-chip ${state.favoritesOnly ? 'is-active' : ''}" data-cmd="toggle-favorites-filter" aria-pressed="${state.favoritesOnly}">
            ♡ Favorites
          </button>
        </div>

        ${
          state.query || state.colorFilter || state.minRating > 0 || state.mediaKind !== 'all' || state.orientation !== 'all' || state.unseenOnly || state.favoritesOnly || state.similarToId
            ? `<button type="button" class="d-filter-chip is-active" data-cmd="clear-filters">Clear filters ×</button>`
            : ''
        }
      </div>
    `;
  }

  function renderGallery(items) {
    if (items.length === 0) {
      return `
        <div class="demo-loading-fallback">
          <strong>No matching assets</strong>
          <p>Adjust your search query, OKLab color swatch, or active folder filter.</p>
          <button type="button" class="btn btn-primary btn-sm" data-cmd="clear-filters">Reset filters</button>
        </div>
      `;
    }

    const modeCls = `mode-${state.displayMode}`;
    const styleVars = `--card-min:${Math.max(150, state.thumbSize)}px; --row-h:${Math.round(state.thumbSize * 0.92)}px;`;

    return `
      <div class="gallery-grid ${modeCls}" style="${styleVars}" role="list" aria-label="Studio assets">
        ${items
          .map((item) => {
            const selected = state.selectedIds.includes(item.id);
            const ar = (item.width / Math.max(1, item.height)).toFixed(3);
            return `
              <article
                class="media-card ${selected ? 'is-selected' : ''}"
                style="--card-ar:${ar};"
                role="listitem"
                tabindex="0"
                data-item-id="${escapeHtml(item.id)}"
                data-focus-key="card:${escapeHtml(item.id)}"
              >
                <div class="media-card-thumb">
                  <img
                    src="${escapeHtml(getItemMediaUrl(item))}"
                    alt="${escapeHtml(item.name)}"
                    width="${item.width}"
                    height="${item.height}"
                    loading="lazy"
                  >
                  <button
                    type="button"
                    class="card-check"
                    data-check-item="${escapeHtml(item.id)}"
                    aria-label="Select ${escapeHtml(item.name)}"
                    aria-pressed="${selected}"
                  >${selected ? '✓' : ''}</button>
                  <span class="card-star-pill"><span class="star-glyph" aria-hidden="true">★</span> ${item.star}</span>
                </div>
                <div class="card-meta">
                  <div class="card-title">${escapeHtml(item.name)}</div>
                  <div class="card-dims">${item.width} × ${item.height}${item.kind === 'video' ? ' · MP4' : ''}</div>
                </div>
              </article>
            `;
          })
          .join('')}
      </div>
    `;
  }

  function renderMoodboard() {
    const cards = engine.getAccessibleMoodboardCards();
    return `
      <div class="d-filter-strip">
        <div class="d-filter-chips">
          <strong style="font-size:0.82rem;">PureRef Moodboard · ${escapeHtml(state.moodboard.name)}</strong>
          <button type="button" class="d-filter-chip" data-cmd="mb-arrange">Auto-Arrange Grid</button>
          <button type="button" class="d-filter-chip" data-cmd="mb-pan-left" aria-label="Pan canvas left">← Pan</button>
          <button type="button" class="d-filter-chip" data-cmd="mb-pan-right" aria-label="Pan canvas right">Pan →</button>
          <button type="button" class="d-filter-chip" data-cmd="mb-reset-view">Reset View</button>
        </div>
        <button type="button" class="d-filter-chip" data-view="all">← Back to Library</button>
      </div>
      <div
        id="sz-mb-viewport"
        class="mb-viewport"
        tabindex="0"
        role="region"
        aria-label="PureRef Moodboard canvas. Use arrow keys to pan, or Tab to a card to move or resize."
      >
        <div class="mb-canvas-layer" style="transform:translate(${state.moodboard.panX}px, ${state.moodboard.panY}px) scale(${state.moodboard.zoom});">
          ${cards
            .map((card) => {
              const item = engine.getItemById(card.itemId);
              if (!item) return '';
              const tf = card.flipH ? 'scaleX(-1)' : 'none';
              const flt = card.grayscale ? 'grayscale(1)' : 'none';
              return `
                <div
                  class="mb-card"
                  tabindex="0"
                  data-mb-card="${escapeHtml(card.id)}"
                  style="left:${card.x}px;top:${card.y}px;width:${card.width}px;height:${card.height}px;z-index:${card.zIndex};"
                >
                  <img src="${escapeHtml(getItemMediaUrl(item))}" alt="${escapeHtml(item.name)}" style="transform:${tf};filter:${flt};">
                  <div class="mb-card-tools">
                    <button type="button" class="mb-tool-btn" data-mb-flag="grayscale" data-mb-id="${escapeHtml(card.id)}" aria-pressed="${card.grayscale}">B&amp;W</button>
                    <button type="button" class="mb-tool-btn" data-mb-flag="flipH" data-mb-id="${escapeHtml(card.id)}" aria-pressed="${card.flipH}">Flip</button>
                    <button type="button" class="mb-tool-btn" data-mb-flag="locked" data-mb-id="${escapeHtml(card.id)}" aria-pressed="${card.locked}">${card.locked ? 'Locked' : 'Lock'}</button>
                    <button type="button" class="mb-tool-btn" data-mb-open="${escapeHtml(item.id)}">View</button>
                  </div>
                </div>
              `;
            })
            .join('')}
        </div>
      </div>
    `;
  }

  function renderInspector(items) {
    const item =
      engine.getItemById(state.primaryId) ||
      items[0] ||
      null;
    if (!item) {
      return `<aside class="d-inspector" aria-label="Info Inspector"><div class="d-inspector-head"><span>Info</span></div><div class="d-inspector-body"><p>Select an item to inspect its palette, tags, notes, and metadata.</p></div></aside>`;
    }

    const idx = Math.max(0, items.findIndex((i) => i.id === item.id));
    const total = items.length;
    const aspect = (item.width / Math.max(1, item.height)).toFixed(2);

    return `
      <aside class="d-inspector" aria-label="Info Inspector">
        <div class="d-inspector-head">
          <span>Info</span>
          <div class="d-inspector-nav">
            <span>${total > 0 ? `${idx + 1} / ${total}` : '0 / 0'}</span>
            <button type="button" class="d-icon-btn" data-cmd="select-prev" aria-label="Previous item">‹</button>
            <button type="button" class="d-icon-btn" data-cmd="select-next" aria-label="Next item">›</button>
            <button type="button" class="d-icon-btn" data-cmd="toggle-inspector" aria-label="Close inspector">×</button>
          </div>
        </div>

        <div class="d-inspector-body">
          <div class="d-insp-preview">
            <img src="${escapeHtml(getItemMediaUrl(item))}" alt="${escapeHtml(item.name)}">
            <span class="d-insp-ext-badge">${escapeHtml(item.ext)}</span>
            <button
              type="button"
              class="d-insp-expand-btn"
              data-cmd="open-viewer"
              data-focus-key="inspector-expand"
              aria-label="Open in Lightbox Viewer"
              title="Open Lightbox Viewer (Space)"
            >⤢</button>
          </div>

          <div class="d-palette-dots" role="group" aria-label="Extracted dominant colors">
            ${item.palette
              .slice(0, 4)
              .map(
                (hex) => `
                  <button
                    type="button"
                    class="d-palette-dot"
                    style="background:${hex}"
                    data-color="${hex}"
                    aria-label="Filter library by color ${hex}"
                    title="Filter by ${hex}"
                  ></button>
                `,
              )
              .join('')}
          </div>

          <div>
            <h3 class="d-insp-title">${escapeHtml(item.name)}</h3>
            <div class="d-insp-sub">${escapeHtml(item.ext)} · ${item.kind === 'video' ? 'Video Study' : 'Image'}</div>
          </div>

          <div class="d-stars-row">
            <div class="d-stars-group" role="group" aria-label="Star rating">
              ${[1, 2, 3, 4, 5]
                .map(
                  (n) => `
                    <button
                      type="button"
                      class="d-star-btn ${n <= item.star ? 'is-lit' : ''}"
                      data-set-star="${n}"
                      aria-label="Rate ${n} stars"
                    >★</button>
                  `,
                )
                .join('')}
            </div>
            <button
              type="button"
              class="d-icon-btn bordered ${item.favorite ? 'is-active' : ''}"
              data-cmd="toggle-fav" data-focus-key="inspector-fav"
              aria-pressed="${item.favorite}"
            >${item.favorite ? '♥ Favorite' : '♡ Favorite'}</button>
          </div>

          <div>
            <div class="d-insp-label">Tags · ${item.tags.length}</div>
            <div class="d-tags-wrap">
              ${item.tags
                .map(
                  (tag) => `
                    <span class="d-tag-pill">
                      <span>${escapeHtml(tag)}</span>
                      <button type="button" data-remove-tag="${escapeHtml(tag)}" aria-label="Remove tag ${escapeHtml(tag)}">×</button>
                    </span>
                  `,
                )
                .join('')}
            </div>
            <form data-form="add-tag">
              <label for="sz-add-tag-input" class="sr-only">Add tag</label>
              <input id="sz-add-tag-input" class="d-insp-input" type="text" placeholder="+ Add tag and press Enter…">
            </form>
          </div>

          <div>
            <label for="sz-notes-input" class="d-insp-label" style="display:block;">Notes</label>
            <textarea id="sz-notes-input" class="d-insp-textarea" data-notes-item="${escapeHtml(item.id)}" placeholder="Add a note…">${escapeHtml(item.notes)}</textarea>
          </div>

          <div>
            <div class="d-insp-label">Properties</div>
            <dl class="d-props-dl">
              <dt>Dimensions</dt><dd>${item.width} × ${item.height}</dd>
              <dt>Aspect Ratio</dt><dd>${aspect}:1</dd>
              <dt>File Size</dt><dd>${formatFileSize(item.sizeBytes)}</dd>
              <dt>Format</dt><dd>${escapeHtml(item.ext)}</dd>
              ${item.exif ? `<dt>Camera</dt><dd>${escapeHtml(item.exif.camera)}</dd>` : ''}
            </dl>
          </div>
        </div>

        <div class="d-inspector-foot">
          <button type="button" class="d-icon-btn" data-cmd="find-similar" title="Find Visually Similar">Similar</button>
          <button type="button" class="d-icon-btn" data-cmd="add-to-board" title="Pin to Moodboard">+ Board</button>
          <button type="button" class="d-icon-btn" data-cmd="open-compare" title="2-Up Compare">Compare</button>
        </div>
      </aside>
    `;
  }

  function renderViewerOverlay(items) {
    if (!state.viewer.open) return '';
    const item = engine.getItemById(state.viewer.itemId);
    if (!item) return '';
    const idx = Math.max(0, items.findIndex((i) => i.id === item.id));
    const v = state.viewer;
    const isVideo = item.kind === 'video' || item.kind === 'gif';
    const vid = v.video;
    const pctNow = Math.min(100, Math.max(0, (vid.currentTime / Math.max(0.1, vid.duration)) * 100));
    const pctA = vid.pointA !== null ? (vid.pointA / vid.duration) * 100 : null;
    const pctB = vid.pointB !== null ? (vid.pointB / vid.duration) * 100 : null;
    const animRotate = isVideo ? `rotate(${((vid.currentTime / vid.duration) * 12 - 6).toFixed(2)}deg)` : '';

    return `
      <div class="viewer-overlay" role="dialog" aria-modal="true" aria-labelledby="sz-viewer-title">
        <div class="viewer-topbar">
          <div style="display:flex;align-items:center;gap:10px;min-width:0;">
            <button type="button" class="d-icon-btn bordered" data-cmd="close-viewer" aria-label="Back to library">←</button>
            <div style="min-width:0;">
              <div id="sz-viewer-title" style="font-weight:700;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;">${escapeHtml(item.name)}</div>
              <div style="font-size:0.74rem;color:var(--d-text-3);font-variant-numeric:tabular-nums;">
                ${idx + 1} / ${items.length} · ${item.width} × ${item.height} · ${escapeHtml(item.ext)}
              </div>
            </div>
          </div>

          <div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;">
            <button type="button" class="d-icon-btn ${v.grayscale ? 'is-active' : ''}" data-cmd="viewer-grayscale" aria-pressed="${v.grayscale}">B&amp;W</button>
            <button type="button" class="d-icon-btn ${v.flipH ? 'is-active' : ''}" data-cmd="viewer-flip" aria-pressed="${v.flipH}">Flip</button>
            <button type="button" class="d-icon-btn ${item.favorite ? 'is-active' : ''}" data-cmd="toggle-fav" data-focus-key="viewer-fav" aria-pressed="${item.favorite}">${item.favorite ? '♥' : '♡'}</button>
            <button type="button" class="d-icon-btn" data-cmd="open-compare">2-Up</button>
            <button type="button" class="d-icon-btn ${state.shortcutsEnabled ? 'is-active' : ''}" data-cmd="toggle-shortcuts" data-focus-key="viewer-shortcuts" aria-pressed="${state.shortcutsEnabled}" aria-label="Single-key shortcuts">Keys</button>
            <button type="button" class="d-icon-btn bordered" data-cmd="viewer-zoom-out" aria-label="Zoom out">−</button>
            <span style="font-variant-numeric:tabular-nums;min-width:44px;text-align:center;">${Math.round(v.zoom * 100)}%</span>
            <button type="button" class="d-icon-btn bordered" data-cmd="viewer-zoom-in" aria-label="Zoom in">+</button>
            <button type="button" class="d-icon-btn bordered" data-cmd="viewer-zoom-fit">Fit</button>
          </div>
        </div>

        <div id="sz-viewer-stage" class="viewer-stage" tabindex="0">
          <button type="button" class="viewer-nav-arrow prev" data-cmd="viewer-prev" aria-label="Previous image">‹</button>
          <img
            class="viewer-stage-media"
            src="${escapeHtml(getItemMediaUrl(item))}"
            alt="${escapeHtml(item.name)}"
            style="transform:translate(${v.panX}px, ${v.panY}px) scale(${v.zoom * (v.flipH ? -1 : 1)}, ${v.zoom}) ${animRotate};filter:${v.grayscale ? 'grayscale(1)' : 'none'};"
          >
          <button type="button" class="viewer-nav-arrow next" data-cmd="viewer-next" aria-label="Next image">›</button>
        </div>

        ${
          isVideo
            ? `
              <div class="video-ab-bar" role="region" aria-label="Video A–B Repeat controls">
                <button type="button" class="d-icon-btn bordered" data-vcmd="play-toggle">${vid.playing ? 'Pause' : 'Play'}</button>
                <button type="button" class="d-icon-btn bordered" data-vcmd="step-back">−1f</button>
                <button type="button" class="d-icon-btn bordered" data-vcmd="step-fwd">+1f</button>
                <span id="sz-video-timecode" style="font-family:var(--font-mono);font-size:0.75rem;font-variant-numeric:tabular-nums;">${formatTimecode(vid.currentTime)} / ${formatTimecode(vid.duration)}</span>
                <div
                  id="sz-video-timeline"
                  class="video-timeline"
                  tabindex="0"
                  role="slider"
                  aria-label="Video timeline"
                  aria-valuemin="0"
                  aria-valuemax="${vid.duration}"
                  aria-valuenow="${vid.currentTime.toFixed(2)}"
                >
                  ${
                    pctA !== null && pctB !== null
                      ? `<div class="video-ab-range" style="left:${pctA}%;width:${Math.max(1, pctB - pctA)}%;"></div>`
                      : ''
                  }
                  <div class="video-playhead" style="left:${pctNow}%;"></div>
                </div>
                <button type="button" class="d-icon-btn bordered ${vid.pointA !== null ? 'is-active' : ''}" data-vcmd="set-a">Set A</button>
                <button type="button" class="d-icon-btn bordered ${vid.pointB !== null ? 'is-active' : ''}" data-vcmd="set-b">Set B</button>
                <button type="button" class="d-icon-btn bordered ${vid.loopAB ? 'is-active' : ''}" data-vcmd="toggle-ab" aria-pressed="${vid.loopAB}">Loop A–B</button>
                <button type="button" class="d-icon-btn" data-vcmd="clear-ab">Clear</button>
                <select class="d-insp-input" style="width:auto;padding:4px 8px;" data-video-speed="1" data-focus-key="video-speed" aria-label="Playback speed">
                  ${[0.25, 0.5, 1, 1.5, 2]
                    .map((sp) => `<option value="${sp}" ${vid.speed === sp ? 'selected' : ''}>${sp}×</option>`)
                    .join('')}
                </select>
              </div>
            `
            : ''
        }

        <div class="viewer-filmstrip" role="region" aria-label="Lightbox filmstrip">
          ${items
            .map(
              (it, i) => `
                <button
                  type="button"
                  class="filmstrip-thumb ${it.id === item.id ? 'is-active' : ''}"
                  data-viewer-pick="${escapeHtml(it.id)}"
                  aria-label="View ${escapeHtml(it.name)} (${i + 1} of ${items.length})"
                >
                  <img src="${escapeHtml(getItemMediaUrl(it))}" alt="">
                  <span class="filmstrip-idx">${i + 1}</span>
                </button>
              `,
            )
            .join('')}
        </div>
      </div>
    `;
  }

  function renderCompareOverlay(items) {
    if (!state.compare.open) return '';
    const left = engine.getItemById(state.compare.leftId);
    const right = engine.getItemById(state.compare.rightId);
    if (!left || !right) return '';
    const renderPane = (side, it, zoom) => `
      <div class="compare-pane">
        <div class="compare-pane-head">
          <select class="d-insp-input" style="max-width:240px;" data-cmp-pick="${side}" aria-label="${side === 'left' ? 'Left comparison asset' : 'Right comparison asset'}">
            ${items
              .map((opt) => `<option value="${escapeHtml(opt.id)}" ${opt.id === it.id ? 'selected' : ''}>${escapeHtml(opt.name)}</option>`)
              .join('')}
          </select>
          <span style="font-size:0.74rem;color:var(--d-text-3);">${it.width} × ${it.height} · ${Math.round(zoom * 100)}%</span>
        </div>
        <div class="compare-pane-stage">
          <img src="${escapeHtml(getItemMediaUrl(it))}" alt="${escapeHtml(it.name)}" style="transform:scale(${zoom});filter:${state.compare.grayscale ? 'grayscale(1)' : 'none'};">
        </div>
      </div>
    `;
    return `
      <div class="viewer-overlay" role="dialog" aria-modal="true" aria-labelledby="sz-compare-title">
        <div class="viewer-topbar">
          <strong id="sz-compare-title">2-Up Side-by-Side Compare</strong>
          <div style="display:flex;gap:6px;">
            <button type="button" class="d-icon-btn bordered" data-cmd="compare-swap">Swap A ↔ B</button>
            <button type="button" class="d-icon-btn bordered ${state.compare.linkedZoom ? 'is-active' : ''}" data-cmd="compare-link-zoom" aria-pressed="${state.compare.linkedZoom}">Linked Zoom</button>
            <button type="button" class="d-icon-btn bordered" data-cmd="compare-zoom-in">+</button>
            <button type="button" class="d-icon-btn bordered" data-cmd="compare-zoom-out">−</button>
            <button type="button" class="d-icon-btn bordered" data-cmd="close-compare">Close ×</button>
          </div>
        </div>
        <div class="compare-grid">
          ${renderPane('left', left, state.compare.zoomLeft)}
          ${renderPane('right', right, state.compare.zoomRight)}
        </div>
      </div>
    `;
  }

  function renderModals() {
    if (activeModal === 'vault') {
      return `
        <div class="demo-modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="sz-vault-title">
          <form class="demo-modal-card" data-form="unlock-vault">
            <h3 id="sz-vault-title">🔒 Unlock Client Vault</h3>
            <p style="margin:0;color:var(--d-text-2);font-size:0.84rem;">Protected folders stay hidden from search, grids, moodboards, and mobile until unlocked. Demo PIN: <code>1234</code>.</p>
            <label for="sz-vault-pin" class="sr-only">Vault passcode</label>
            <input id="sz-vault-pin" class="d-insp-input" type="password" inputmode="numeric" placeholder="Enter PIN (1234)" autocomplete="off">
            ${vaultError ? `<div style="color:#f4765a;font-size:0.8rem;">${escapeHtml(vaultError)}</div>` : ''}
            <div style="display:flex;justify-content:flex-end;gap:8px;">
              <button type="button" class="d-icon-btn bordered" data-cmd="close-modal">Cancel</button>
              <button type="submit" class="btn btn-primary btn-sm">Unlock</button>
            </div>
          </form>
        </div>
      `;
    }
    if (activeModal === 'smart-folder') {
      return `
        <div class="demo-modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="sz-sf-title">
          <form class="demo-modal-card" data-form="create-smart-folder">
            <h3 id="sz-sf-title">Create Live Smart Folder</h3>
            <label for="sz-sf-name" style="font-size:0.78rem;color:var(--d-text-2);">Name</label>
            <input id="sz-sf-name" class="d-insp-input" type="text" placeholder="e.g. 5-Star Kyoto Studies" required>
            <label for="sz-sf-tag" style="font-size:0.78rem;color:var(--d-text-2);">Required Tag (optional)</label>
            <input id="sz-sf-tag" class="d-insp-input" type="text" placeholder="e.g. kyoto, craft, minimal">
            <label for="sz-sf-star" style="font-size:0.78rem;color:var(--d-text-2);">Minimum Rating</label>
            <select id="sz-sf-star" class="d-insp-input">
              <option value="0">Any rating</option>
              <option value="4">4★ and up</option>
              <option value="5">5★ only</option>
            </select>
            <div style="display:flex;justify-content:flex-end;gap:8px;">
              <button type="button" class="d-icon-btn bordered" data-cmd="close-modal">Cancel</button>
              <button type="submit" class="btn btn-primary btn-sm">Create Folder</button>
            </div>
          </form>
        </div>
      `;
    }
    if (activeModal === 'shortcuts') {
      return `
        <div class="demo-modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="sz-keys-title">
          <div class="demo-modal-card">
            <h3 id="sz-keys-title">Keyboard Shortcuts</h3>
            <dl class="d-props-dl">
              <dt><kbd>Space</kbd></dt><dd>Open / Close Lightbox Viewer</dd>
              <dt><kbd>/</kbd> or <kbd>Ctrl+K</kbd></dt><dd>Focus Search &amp; Query DSL</dd>
              <dt><kbd>←</kbd> / <kbd>→</kbd></dt><dd>Previous / Next Asset</dd>
              <dt><kbd>G</kbd></dt><dd>Toggle Grayscale Value Check</dd>
              <dt><kbd>I</kbd></dt><dd>Toggle Info Inspector</dd>
              <dt><kbd>Esc</kbd></dt><dd>Close Viewer or Modal</dd>
            </dl>
            <div style="display:flex;justify-content:flex-end;">
              <button type="button" class="btn btn-primary btn-sm" data-cmd="close-modal">Done</button>
            </div>
          </div>
        </div>
      `;
    }
    return '';
  }

  function render() {
    const focusSnap = captureFocusState(mountEl);
    const items = engine.getFilteredItems();
    const counts = engine.getCounts();
    const selectedItem = engine.getItemById(state.primaryId) || items[0] || null;
    const iconSrc =
      state.theme === 'light'
        ? './assets/suzaku-icon-light-64.png'
        : './assets/suzaku-icon-dark-64.png';

    mountEl.dataset.theme = state.theme;
    mountEl.classList.toggle('is-fullscreen', state.fullscreen);

    const workspaceClasses = [
      'desktop-workspace',
      state.inspectorOpen ? '' : 'inspector-closed',
      state.sidebarOpen ? 'sidebar-drawer-open' : '',
    ]
      .filter(Boolean)
      .join(' ');

    mountEl.innerHTML = `
      <div class="d-titlebar">
        <div class="d-titlebar-left">
          <button type="button" class="d-icon-btn" data-cmd="toggle-sidebar" aria-label="Toggle sidebar">☰</button>
          <span class="d-lib-brand">
            <img src="${iconSrc}" alt="" width="20" height="20">
            <span class="d-crumb">${escapeHtml(activeViewTitle(engine))}</span>
          </span>
        </div>

        <div class="d-titlebar-center">
          <div class="d-search-pill">
            <label for="sz-search-input" class="sr-only">Search library</label>
            <input
              id="sz-search-input"
              type="search"
              value="${escapeHtml(state.query)}"
              placeholder="Search… (e.g. star>=5 tag:kyoto)"
              autocomplete="off"
              spellcheck="false"
            >
          </div>
          <div class="d-slider-wrap">
            <label for="sz-thumb-slider" class="sr-only">Thumbnail size</label>
            <span aria-hidden="true">−</span>
            <input id="sz-thumb-slider" type="range" min="140" max="280" value="${state.thumbSize}">
            <span aria-hidden="true">+</span>
          </div>
        </div>

        <div class="d-titlebar-right">
          <div class="d-device-tabs" role="tablist" aria-label="Device mode">
            <button type="button" id="sz-tab-desktop" class="d-device-tab" role="tab" aria-selected="${state.deviceMode === 'desktop'}" aria-controls="sz-tabpanel-desktop" data-device="desktop">Desktop</button>
            <button type="button" id="sz-tab-mobile" class="d-device-tab" role="tab" aria-selected="${state.deviceMode === 'mobile'}" aria-controls="sz-tabpanel-mobile" data-device="mobile">iOS</button>
          </div>
          <button type="button" class="d-icon-btn d-layout-btn ${state.displayMode === 'justified' ? 'is-active' : ''}" data-cmd="cycle-layout" title="Switch Justified / Grid layout">${state.displayMode === 'justified' ? 'Justified' : 'Grid'}</button>
          <button type="button" class="d-icon-btn" data-cmd="toggle-demo-theme" aria-label="Toggle demo Light or Dark theme" title="Toggle Demo Theme">${state.theme === 'dark' ? '☀' : '☾'}</button>
          <button type="button" class="d-icon-btn d-desktop-only-ctl ${state.shortcutsEnabled ? 'is-active' : ''}" data-cmd="toggle-shortcuts" data-focus-key="titlebar-shortcuts" aria-pressed="${state.shortcutsEnabled}" title="Single-key shortcuts">Keys</button>
          <button type="button" class="d-icon-btn d-desktop-only-ctl" data-cmd="open-shortcuts" aria-label="Show keyboard shortcuts" title="Keyboard shortcuts">?</button>
          <button type="button" class="d-icon-btn ${state.inspectorOpen ? 'is-active' : ''}" data-cmd="toggle-inspector" aria-pressed="${state.inspectorOpen}" title="Toggle Info Inspector">Info</button>
          <button type="button" class="d-icon-btn" data-cmd="toggle-fullscreen" aria-label="${state.fullscreen ? 'Exit fullscreen' : 'Enter fullscreen'}">${state.fullscreen ? '⤡' : '⤢'}</button>
        </div>
      </div>

      <div id="sz-tabpanel-desktop" role="tabpanel" aria-labelledby="sz-tab-desktop" ${state.deviceMode !== 'desktop' ? 'hidden' : ''} style="display:${state.deviceMode === 'desktop' ? 'flex' : 'none'};flex:1 1 auto;min-height:0;">
        <div class="${workspaceClasses}" style="width:100%;">
          <div class="d-drawer-scrim" data-cmd="close-drawers" aria-hidden="true"></div>
          ${renderSidebar(counts)}
          <div class="d-main">
            ${
              state.activeView === 'moodboard'
                ? renderMoodboard()
                : `
                  ${renderFilterStrip()}
                  <div class="d-canvas-scroll">
                    ${renderGallery(items)}
                  </div>
                `
            }
            <div class="d-statusbar">
              <span class="d-statusbar-text">${items.length} items · ${state.selectedIds.length} selected${selectedItem ? ` · ${escapeHtml(selectedItem.name)}` : ''}</span>
              <span class="d-statusbar-meta">${state.displayMode === 'justified' ? 'Justified' : 'Grid'} · Studio.library</span>
              <div class="d-statusbar-mobile-actions">
                <button type="button" class="d-icon-btn bordered" data-cmd="open-viewer" ${selectedItem ? '' : 'disabled'}>View</button>
                <button type="button" class="d-icon-btn bordered ${state.inspectorOpen ? 'is-active' : ''}" data-cmd="toggle-inspector" aria-pressed="${state.inspectorOpen}">Info</button>
              </div>
            </div>
          </div>
          ${renderInspector(items)}
        </div>
      </div>

      <div id="sz-tabpanel-mobile" role="tabpanel" aria-labelledby="sz-tab-mobile" ${state.deviceMode !== 'mobile' ? 'hidden' : ''} class="mobile-demo-stage" style="display:${state.deviceMode === 'mobile' ? 'flex' : 'none'};">
        <div class="mobile-device-shell">
          <img
            src="${state.theme === 'light' ? './assets/screenshots/ios-light-grid.webp' : './assets/screenshots/ios-dark-grid.webp'}"
            alt="Suzaku iOS Liquid Glass companion app showing synced studio grid"
            width="720"
            height="1565"
          >
        </div>
      </div>

      ${renderViewerOverlay(items)}
      ${renderCompareOverlay(items)}
      ${renderModals()}
    `;

    restoreFocusState(mountEl, focusSnap);
    syncVideoLoop();
  }

  function isMotionPaused() {
    return typeof document !== 'undefined' && document.documentElement?.dataset?.motionPaused === 'true';
  }

  function syncVideoLoop() {
    if (videoTimer) {
      clearInterval(videoTimer);
      videoTimer = null;
    }
    if (!state.viewer.open) return;
    const item = engine.getItemById(state.viewer.itemId);
    if (!item || (item.kind !== 'video' && item.kind !== 'gif')) return;
    if (!state.viewer.video.playing || isMotionPaused()) return;
    if (typeof setInterval !== 'function') return;
    videoTimer = setInterval(() => {
      if (isMotionPaused()) {
        clearInterval(videoTimer);
        videoTimer = null;
        return;
      }
      state.viewer.video = videoAdvanceTime(state.viewer.video, 0.12);
      const timecodeEl = mountEl.querySelector('#sz-video-timecode');
      if (timecodeEl) {
        timecodeEl.textContent = `${formatTimecode(state.viewer.video.currentTime)} / ${formatTimecode(state.viewer.video.duration)}`;
      }
      const slider = mountEl.querySelector('#sz-video-timeline');
      if (slider) {
        slider.setAttribute('aria-valuenow', state.viewer.video.currentTime.toFixed(2));
        const head = slider.querySelector('.video-playhead');
        if (head) {
          const pct = Math.min(100, (state.viewer.video.currentTime / Math.max(0.1, state.viewer.video.duration)) * 100);
          head.style.left = `${pct}%`;
        }
      }
    }, 120);
  }

  function handleMountKeydown(ev) {
    const target = ev.target;
    const hasMod = Boolean(ev.ctrlKey || ev.metaKey || ev.altKey);

    if (hasMod) {
      if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === 'k') {
        ev.preventDefault();
        mountEl.querySelector('#sz-search-input')?.focus();
      }
      return;
    }

    if (ev.key === 'Escape') {
      if (activeModal) {
        activeModal = null;
        render();
      } else if (state.compare.open) {
        state.compare.open = false;
        render();
      } else if (state.viewer.open) {
        state.viewer.open = false;
        render();
      } else if (state.sidebarOpen) {
        state.sidebarOpen = false;
        render();
        mountEl.querySelector?.('[data-cmd="toggle-sidebar"]')?.focus?.();
      } else if (state.inspectorOpen && isNarrowDrawerViewport()) {
        state.inspectorOpen = false;
        render();
        mountEl.querySelector?.('[data-cmd="toggle-inspector"]')?.focus?.();
      } else if (state.fullscreen) {
        state.fullscreen = false;
        render();
      }
      return;
    }

    if (isEditableTarget(target)) return;

    // Video timeline slider keyboard scrubbing
    if (target?.id === 'sz-video-timeline') {
      if (ev.key === 'ArrowLeft') {
        ev.preventDefault();
        state.viewer.video = videoStepFrame(state.viewer.video, -6);
        render();
      } else if (ev.key === 'ArrowRight') {
        ev.preventDefault();
        state.viewer.video = videoStepFrame(state.viewer.video, 6);
        render();
      }
      return;
    }

    // Moodboard card keyboard nudge/scale
    if (target?.hasAttribute?.('data-mb-card')) {
      const cardId = target.getAttribute('data-mb-card');
      const step = ev.shiftKey ? 32 : 12;
      if (ev.key === 'ArrowLeft') { ev.preventDefault(); engine.nudgeMoodboardCard(cardId, -step, 0); render(); return; }
      if (ev.key === 'ArrowRight') { ev.preventDefault(); engine.nudgeMoodboardCard(cardId, step, 0); render(); return; }
      if (ev.key === 'ArrowUp') { ev.preventDefault(); engine.nudgeMoodboardCard(cardId, 0, -step); render(); return; }
      if (ev.key === 'ArrowDown') { ev.preventDefault(); engine.nudgeMoodboardCard(cardId, 0, step); render(); return; }
      if (ev.key === '+' || ev.key === '=') { ev.preventDefault(); engine.scaleMoodboardCard(cardId, 20); render(); return; }
      if (ev.key === '-') { ev.preventDefault(); engine.scaleMoodboardCard(cardId, -20); render(); return; }
    }

    // Moodboard viewport pan
    if (target?.id === 'sz-mb-viewport') {
      if (ev.key === 'ArrowLeft') { ev.preventDefault(); engine.panMoodboard(40, 0); render(); return; }
      if (ev.key === 'ArrowRight') { ev.preventDefault(); engine.panMoodboard(-40, 0); render(); return; }
      if (ev.key === 'ArrowUp') { ev.preventDefault(); engine.panMoodboard(0, 40); render(); return; }
      if (ev.key === 'ArrowDown') { ev.preventDefault(); engine.panMoodboard(0, -40); render(); return; }
    }

    // Viewer navigation
    if (state.viewer.open) {
      if (ev.key === 'ArrowRight') { ev.preventDefault(); engine.stepViewer(1); render(); return; }
      if (ev.key === 'ArrowLeft') { ev.preventDefault(); engine.stepViewer(-1); render(); return; }
      if (state.shortcutsEnabled && ev.key.toLowerCase() === 'g') {
        ev.preventDefault();
        state.viewer.grayscale = !state.viewer.grayscale;
        render();
        return;
      }
    }

    if (ev.key === ' ' && !isInteractiveSpaceTarget(target)) {
      ev.preventDefault();
      if (state.viewer.open) {
        state.viewer.open = false;
      } else if (state.primaryId) {
        engine.openViewer(state.primaryId);
      }
      render();
      return;
    }

    if (ev.key === 'Enter' && target?.hasAttribute?.('data-item-id')) {
      ev.preventDefault();
      engine.openViewer(target.getAttribute('data-item-id'));
      render();
      return;
    }

    if (!state.shortcutsEnabled) return;

    if (ev.key === '/') {
      ev.preventDefault();
      mountEl.querySelector('#sz-search-input')?.focus();
    } else if (ev.key.toLowerCase() === 'i') {
      state.inspectorOpen = !state.inspectorOpen;
      render();
    }
  }

  mountEl.addEventListener('keydown', handleMountKeydown);

  mountEl.addEventListener('click', (ev) => {
    const el = ev.target instanceof Element ? ev.target : null;
    if (!el) return;

    const viewBtn = el.closest('[data-view]');
    if (viewBtn) {
      const nextView = viewBtn.getAttribute('data-view');
      if (nextView === `folder:${VAULT_FOLDER_ID}` && !state.vaultUnlocked) {
        activeModal = 'vault';
        vaultError = '';
        render();
        return;
      }
      if (nextView === 'all-tags') {
        state.activeView = 'all';
        notify('Click any tag in the Info Inspector or type tag:kyoto in search.');
      } else {
        state.activeView = nextView;
      }
      state.sidebarOpen = false;
      render();
      return;
    }

    const devBtn = el.closest('[data-device]');
    if (devBtn) {
      state.deviceMode = devBtn.getAttribute('data-device');
      render();
      return;
    }

    const colorBtn = el.closest('[data-color]');
    if (colorBtn) {
      const hex = colorBtn.getAttribute('data-color');
      state.colorFilter = state.colorFilter === hex ? null : hex;
      render();
      return;
    }

    const starBtn = el.closest('[data-set-star]');
    if (starBtn && state.primaryId) {
      engine.updateItem(state.primaryId, { star: Number(starBtn.getAttribute('data-set-star')) });
      render();
      return;
    }

    const rmTagBtn = el.closest('[data-remove-tag]');
    if (rmTagBtn && state.primaryId) {
      engine.removeTagFromItem(state.primaryId, rmTagBtn.getAttribute('data-remove-tag'));
      render();
      return;
    }

    const checkBtn = el.closest('[data-check-item]');
    if (checkBtn) {
      engine.selectItem(checkBtn.getAttribute('data-check-item'), { multi: true });
      render();
      return;
    }

    const pickViewer = el.closest('[data-viewer-pick]');
    if (pickViewer) {
      engine.openViewer(pickViewer.getAttribute('data-viewer-pick'));
      render();
      return;
    }

    const mbFlag = el.closest('[data-mb-flag]');
    if (mbFlag) {
      engine.toggleMoodboardCardFlag(mbFlag.getAttribute('data-mb-id'), mbFlag.getAttribute('data-mb-flag'));
      render();
      return;
    }

    const mbOpen = el.closest('[data-mb-open]');
    if (mbOpen) {
      engine.openViewer(mbOpen.getAttribute('data-mb-open'));
      render();
      return;
    }

    const vcmd = el.closest('[data-vcmd]');
    if (vcmd) {
      const act = vcmd.getAttribute('data-vcmd');
      const vid = state.viewer.video;
      if (act === 'play-toggle') state.viewer.video = { ...vid, playing: !vid.playing };
      else if (act === 'step-back') state.viewer.video = videoStepFrame(vid, -1);
      else if (act === 'step-fwd') state.viewer.video = videoStepFrame(vid, 1);
      else if (act === 'set-a') state.viewer.video = videoSetPointA(vid);
      else if (act === 'set-b') state.viewer.video = videoSetPointB(vid);
      else if (act === 'toggle-ab') state.viewer.video = videoToggleLoopAB(vid);
      else if (act === 'clear-ab') state.viewer.video = videoClearAB(vid);
      render();
      return;
    }

    const orientBtn = el.closest('[data-cycle-orient]');
    if (orientBtn) {
      const seq = ['all', 'landscape', 'portrait', 'square'];
      state.orientation = seq[(seq.indexOf(state.orientation) + 1) % seq.length];
      render();
      return;
    }

    const ratingBtn = el.closest('[data-cycle-rating]');
    if (ratingBtn) {
      const seq = [0, 4, 5];
      state.minRating = seq[(seq.indexOf(state.minRating) + 1) % seq.length];
      render();
      return;
    }

    const kindBtn = el.closest('[data-cycle-kind]');
    if (kindBtn) {
      const seq = ['all', 'image', 'vector', 'video'];
      state.mediaKind = seq[(seq.indexOf(state.mediaKind) + 1) % seq.length];
      render();
      return;
    }

    const cmdBtn = el.closest('[data-cmd]');
    if (cmdBtn) {
      const cmd = cmdBtn.getAttribute('data-cmd');
      switch (cmd) {
        case 'toggle-sidebar':
          state.sidebarOpen = !state.sidebarOpen;
          if (state.sidebarOpen && isNarrowDrawerViewport()) {
            state.inspectorOpen = false;
          }
          break;
        case 'toggle-inspector':
          state.inspectorOpen = !state.inspectorOpen;
          if (state.inspectorOpen && isNarrowDrawerViewport()) {
            state.sidebarOpen = false;
          }
          break;
        case 'close-drawers': {
          const hadSidebar = state.sidebarOpen;
          const hadNarrowInspector = state.inspectorOpen && isNarrowDrawerViewport();
          state.sidebarOpen = false;
          if (hadNarrowInspector) {
            state.inspectorOpen = false;
          }
          render();
          if (hadSidebar) mountEl.querySelector?.('[data-cmd="toggle-sidebar"]')?.focus?.();
          else if (hadNarrowInspector) mountEl.querySelector?.('[data-cmd="toggle-inspector"]')?.focus?.();
          return;
        }
        case 'toggle-demo-theme':
          themeUserOverridden = true;
          state.theme = state.theme === 'dark' ? 'light' : 'dark';
          break;
        case 'toggle-fullscreen':
          state.fullscreen = !state.fullscreen;
          break;
        case 'toggle-shortcuts':
          state.shortcutsEnabled = !state.shortcutsEnabled;
          break;
        case 'cycle-layout':
          state.displayMode = state.displayMode === 'justified' ? 'grid' : 'justified';
          break;
        case 'toggle-unseen':
          state.unseenOnly = !state.unseenOnly;
          break;
        case 'toggle-favorites-filter':
          state.favoritesOnly = !state.favoritesOnly;
          break;
        case 'clear-filters':
          engine.clearFilters();
          break;
        case 'focus-search':
          mountEl.querySelector('#sz-search-input')?.focus();
          return;
        case 'demo-import':
          notify('In Suzaku Desktop, drag files or adopt an existing Eagle .library in place.');
          return;
        case 'open-vault':
          activeModal = 'vault';
          vaultError = '';
          break;
        case 'lock-vault':
          engine.lockVault();
          notify('Client Vault locked — confidential items hidden.');
          break;
        case 'open-smart-folder':
          activeModal = 'smart-folder';
          break;
        case 'open-shortcuts':
          activeModal = 'shortcuts';
          break;
        case 'close-modal':
          activeModal = null;
          break;
        case 'open-viewer':
          if (state.primaryId) engine.openViewer(state.primaryId);
          break;
        case 'close-viewer':
          state.viewer.open = false;
          break;
        case 'viewer-prev':
          engine.stepViewer(-1);
          break;
        case 'viewer-next':
          engine.stepViewer(1);
          break;
        case 'viewer-grayscale':
          state.viewer.grayscale = !state.viewer.grayscale;
          break;
        case 'viewer-flip':
          state.viewer.flipH = !state.viewer.flipH;
          break;
        case 'viewer-zoom-in':
          state.viewer.zoom = Math.min(3, Number((state.viewer.zoom + 0.25).toFixed(2)));
          break;
        case 'viewer-zoom-out':
          state.viewer.zoom = Math.max(0.5, Number((state.viewer.zoom - 0.25).toFixed(2)));
          break;
        case 'viewer-zoom-fit':
          state.viewer.zoom = 1;
          state.viewer.panX = 0;
          state.viewer.panY = 0;
          break;
        case 'toggle-fav': {
          const id = state.viewer.open ? state.viewer.itemId : state.primaryId;
          const it = engine.getItemById(id);
          if (it) engine.updateItem(id, { favorite: !it.favorite });
          break;
        }
        case 'select-prev':
        case 'select-next': {
          const list = engine.getFilteredItems();
          if (list.length > 0) {
            const idx = list.findIndex((x) => x.id === state.primaryId);
            const delta = cmd === 'select-next' ? 1 : -1;
            const next = list[(idx + delta + list.length) % list.length];
            engine.selectItem(next.id);
          }
          break;
        }
        case 'find-similar':
          state.similarToId = state.similarToId === state.primaryId ? null : state.primaryId;
          break;
        case 'add-to-board':
          if (state.primaryId) {
            engine.addToMoodboard(state.primaryId);
            state.activeView = 'moodboard';
            notify('Added reference to Studio Key References moodboard.');
          }
          break;
        case 'open-compare':
          state.viewer.open = false;
          engine.openCompare();
          break;
        case 'close-compare':
          state.compare.open = false;
          break;
        case 'compare-swap':
          engine.swapCompare();
          break;
        case 'compare-link-zoom':
          state.compare.linkedZoom = !state.compare.linkedZoom;
          break;
        case 'compare-zoom-in':
          engine.setCompareZoom('left', state.compare.zoomLeft + 0.25);
          break;
        case 'compare-zoom-out':
          engine.setCompareZoom('left', state.compare.zoomLeft - 0.25);
          break;
        case 'mb-arrange':
          engine.arrangeMoodboard();
          break;
        case 'mb-pan-left':
          engine.panMoodboard(48, 0);
          break;
        case 'mb-pan-right':
          engine.panMoodboard(-48, 0);
          break;
        case 'mb-reset-view':
          state.moodboard.panX = 0;
          state.moodboard.panY = 0;
          state.moodboard.zoom = 1;
          break;
        default:
          break;
      }
      render();
      return;
    }

    const card = el.closest('[data-item-id]');
    if (card) {
      const id = card.getAttribute('data-item-id');
      engine.selectItem(id, { multi: ev.ctrlKey || ev.metaKey, range: ev.shiftKey });
      render();
    }
  });

  mountEl.addEventListener('dblclick', (ev) => {
    const el = ev.target instanceof Element ? ev.target : null;
    const card = el?.closest('[data-item-id]');
    if (card) {
      engine.openViewer(card.getAttribute('data-item-id'));
      render();
    }
  });

  mountEl.addEventListener('input', (ev) => {
    const t = ev.target;
    if (!(t instanceof HTMLElement)) return;
    if (t.id === 'sz-search-input') {
      state.query = t.value;
      render();
    } else if (t.id === 'sz-thumb-slider') {
      state.thumbSize = Number(t.value);
      render();
    } else if (t.hasAttribute('data-notes-item')) {
      engine.updateItem(t.getAttribute('data-notes-item'), { notes: t.value });
    }
  });

  mountEl.addEventListener('change', (ev) => {
    const t = ev.target;
    if (!(t instanceof HTMLElement)) return;
    if (t.hasAttribute('data-video-speed')) {
      state.viewer.video = { ...state.viewer.video, speed: Number(t.value) || 1 };
      render();
    } else if (t.hasAttribute('data-cmp-pick')) {
      const side = t.getAttribute('data-cmp-pick');
      if (side === 'left') state.compare.leftId = t.value;
      else state.compare.rightId = t.value;
      render();
    }
  });

  mountEl.addEventListener('submit', (ev) => {
    const form = ev.target instanceof HTMLFormElement ? ev.target : null;
    if (!form) return;
    ev.preventDefault();
    const kind = form.getAttribute('data-form');
    if (kind === 'add-tag' && state.primaryId) {
      const input = form.querySelector('#sz-add-tag-input');
      if (input?.value) {
        engine.addTagToItem(state.primaryId, input.value);
        input.value = '';
        render();
      }
    } else if (kind === 'unlock-vault') {
      const input = form.querySelector('#sz-vault-pin');
      const res = engine.unlockVault(input?.value || '');
      if (res.ok) {
        activeModal = null;
        vaultError = '';
        notify('Client Vault unlocked.');
      } else {
        vaultError = res.error;
      }
      render();
    } else if (kind === 'create-smart-folder') {
      const name = form.querySelector('#sz-sf-name')?.value || '';
      const tag = form.querySelector('#sz-sf-tag')?.value || '';
      const minStar = Number(form.querySelector('#sz-sf-star')?.value || 0);
      const res = engine.createSmartFolder({ name, tag, minStar: minStar || null });
      if (res.ok) {
        activeModal = null;
        notify(`Created Smart Folder "${res.smartFolder.name}".`);
      }
      render();
    }
  });

  // Pointer drag for PureRef Moodboard cards
  mountEl.addEventListener('pointerdown', (ev) => {
    const el = ev.target instanceof Element ? ev.target : null;
    if (!el || el.closest('button')) return;
    const cardEl = el.closest('[data-mb-card]');
    if (!cardEl) return;
    const cardId = cardEl.getAttribute('data-mb-card');
    const card = state.moodboard.cards.find((c) => c.id === cardId);
    if (!card || card.locked) return;
    draggingCard = { id: cardId, startX: ev.clientX, startY: ev.clientY, origX: card.x, origY: card.y };
  });

  if (typeof window !== 'undefined') {
    window.addEventListener('pointermove', (ev) => {
      if (!draggingCard) return;
      const dx = (ev.clientX - draggingCard.startX) / state.moodboard.zoom;
      const dy = (ev.clientY - draggingCard.startY) / state.moodboard.zoom;
      engine.moveMoodboardCard(draggingCard.id, draggingCard.origX + dx, draggingCard.origY + dy);
      const el = mountEl.querySelector(`[data-mb-card="${draggingCard.id}"]`);
      if (el) {
        el.style.left = `${Math.round(draggingCard.origX + dx)}px`;
        el.style.top = `${Math.round(draggingCard.origY + dy)}px`;
      }
    });
    window.addEventListener('pointerup', () => {
      draggingCard = null;
    });
    window.addEventListener('suzaku:themechange', (ev) => {
      if (themeUserOverridden) return;
      const next = ev?.detail?.theme;
      if (next === 'light' || next === 'dark') {
        state.theme = next;
        render();
      }
    });
    window.addEventListener('suzaku:motionchange', () => {
      syncVideoLoop();
    });
  }

  function runQuickAction(action) {
    state.deviceMode = 'desktop';
    state.viewer.open = false;
    state.compare.open = false;
    activeModal = null;

    switch (action) {
      case 'fullscreen':
        state.fullscreen = !state.fullscreen;
        break;
      case 'color-vermilion':
        engine.clearFilters();
        state.activeView = 'all';
        state.colorFilter = '#d84827';
        break;
      case 'query-dsl':
        engine.clearFilters();
        state.activeView = 'all';
        state.query = 'star>=5 tag:kyoto';
        break;
      case 'viewer':
        engine.clearFilters();
        state.activeView = 'all';
        engine.openViewer('sz-01');
        break;
      case 'video-ab':
        engine.clearFilters();
        state.activeView = 'all';
        engine.openViewer('sz-04');
        state.viewer.video = videoSetPointB(videoSetPointA(state.viewer.video, 2.5), 7.0);
        break;
      case 'compare':
        engine.clearFilters();
        engine.openCompare('sz-01', 'sz-10');
        break;
      case 'moodboard':
        state.activeView = 'moodboard';
        break;
      case 'vault':
        activeModal = 'vault';
        vaultError = '';
        break;
      case 'mobile':
        state.deviceMode = 'mobile';
        break;
      default:
        break;
    }
    render();
  }

  render();

  return {
    engine,
    render,
    runQuickAction,
    handleMountKeydown,
  };
}
