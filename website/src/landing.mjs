/**
 * Suzaku Flagship Landing Page bootstrapper:
 * - Theme-aware Light/Dark subtle ambient canvas with bottom-right Pause/Resume control
 * - Hero real-screenshot switcher & Real Screenshots Showcase (Desktop + iOS)
 * - Offers the matching release and loads the sample library only on request
 * - Live GitHub stars, mobile nav drawer, and AltStore copy toast
 */

import {
  SITE_CANONICAL_ORIGIN,
  createHeroMotionController,
  initGitHubStars,
  initScrollReveals,
  initThemeToggle,
  wireMobileNavDrawer,
} from './site-chrome.mjs';

export { createHeroMotionController, wireMobileNavDrawer };

const ALTSTORE_SOURCE_URL = `${SITE_CANONICAL_ORIGIN}/altstore-source.json`;

// Suggest a file locally. A browser can obscure its architecture, so keep the
// requirements visible and leave every platform accessible without JavaScript.
export function suggestedDownload({ platform = '', userAgent = '', maxTouchPoints = 0 }) {
  const device = `${platform} ${userAgent}`;
  if (/CrOS|Windows Phone/i.test(device)) return null;
  if (/iPhone|iPad|iPod/i.test(device) || (/Mac/i.test(platform) && maxTouchPoints > 1)) {
    return ['ios', 'iPhone & iPad', 'iOS 16+ · $3.99 in the US · Free IPA below'];
  }
  if (/Android/i.test(device)) {
    return ['android', 'Android', 'Android 8.0+ · ARM64 APK'];
  }
  if (/Windows|Win32|Win64/i.test(device)) {
    return ['windows', 'Windows', 'Windows 10/11 · x64 · Microsoft-signed Store installer'];
  }
  if (/Macintosh|MacIntel|Mac OS X/i.test(device)) {
    return ['macos', 'macOS', 'Apple Silicon · macOS 13+ · DMG'];
  }
  if (/Linux/i.test(device)) {
    if (/aarch64|arm64/i.test(device)) return ['linux-arm-appimage', 'Linux', 'ARM64 AppImage · glibc 2.35+'];
    if (/x86_64|amd64/i.test(device)) return ['linux-appimage', 'Linux', 'x64 AppImage · glibc 2.35+'];
  }
  return null;
}

export function initDownload(doc, device) {
  const choice = suggestedDownload(device);
  const button = doc.getElementById('hero-download');
  if (!button || !choice) return;
  const [key, name, requirements] = choice;
  if (key === 'ios' || key === 'android') {
    // Keep keyboard navigation in the same order as the mobile download cards.
    const card = doc.getElementById(`${key}-downloads`);
    card?.parentElement?.prepend(card);
  }
  // Store releases can differ from the latest GitHub version.
  if (key === 'ios' || key === 'windows') {
    const listing = doc.getElementById(key === 'ios' ? 'hero-app-store' : 'hero-microsoft-store');
    if (!listing) return;
    // Promote the official badge without duplicating it in the platform row.
    listing.setAttribute('aria-describedby', 'download-detail');
    button.replaceWith(listing);
    doc.getElementById('download-detail').textContent = requirements;
    doc.querySelector('[data-all-downloads]').hidden = false;
    return;
  }
  // Reuse the exact link checked by the Pages build. Until it resolves to a
  // published package, the primary action stays on the platform chooser.
  const url = doc.querySelector(`[data-release="${key}"]`)?.getAttribute('href');
  const release = url?.match(/^https:\/\/github\.com\/Fredddi43\/suzaku\/releases\/download\/(v\d+\.\d+\.\d+)\/[\w.-]+$/);
  if (!release) return;
  if (key === 'linux-arm-appimage') {
    // Keep the explicit x64 and ARM64 choices in the full list unchanged.
    for (const link of doc.querySelectorAll('.hero-platforms .linux, .dl-btn .linux')) {
      const download = link.closest('a');
      download.href = url;
      download.setAttribute('aria-label', 'Download for Linux (ARM64 AppImage)');
      const detail = download.querySelector('small');
      if (detail) detail.textContent = 'ARM64 · AppImage';
    }
  }
  const version = doc.querySelector('[data-release-version]');
  version.textContent = release[1];
  version.hidden = false;
  version.parentElement.href = `https://github.com/Fredddi43/suzaku/releases/tag/${release[1]}`;
  button.href = url;
  button.querySelector('[data-download-label]').textContent = `Download for ${name}`;
  const imageLabel = url.endsWith('-unnotarized.dmg') ? 'Unnotarized DMG' : 'Notarized DMG';
  doc.getElementById('download-detail').textContent = key === 'macos'
    ? requirements.replace('DMG', imageLabel) : requirements;
  doc.querySelector('[data-all-downloads]').hidden = false;
}

const SHOWCASE_ITEMS = {
  'desktop-dark': {
    src: './assets/screenshots/desktop-studio-dark.webp',
    alt: 'Suzaku Desktop Dark Grid showing Studio.library with justified layout, folder sidebar, filter strip, and right-docked Info Inspector',
    title: 'Suzaku Desktop · Obsidian Studio Dark',
    desc: 'Justified gallery canvas with OKLab palette extraction, folder tree, filter strip, and docked Info Inspector.',
    tag: 'macOS / Windows / Linux · Dark Mode',
    isIos: false,
  },
  'desktop-light': {
    src: './assets/screenshots/desktop-studio-light.webp',
    alt: 'Suzaku Desktop Light Paper mode showing Studio.library with warm Museum Alabaster surfaces and justified reference grid',
    title: 'Suzaku Desktop · Museum Alabaster Light',
    desc: 'Warm daylight paper surfaces tuned for print, architecture, and editorial color evaluation.',
    tag: 'macOS / Windows / Linux · Light Mode',
    isIos: false,
  },
  'desktop-viewer': {
    src: './assets/screenshots/desktop-studio-viewer.webp',
    alt: 'Suzaku Desktop Lightbox Viewer displaying Kyoto Museum Atrium full-bleed with zoom controls and bottom filmstrip',
    title: 'Suzaku Desktop · Full-Bleed Lightbox & Filmstrip',
    desc: 'Distraction-free study stage with 1:1 / Fit zoom, grayscale value checks, transform tools, and bottom filmstrip.',
    tag: 'Lightbox Viewer · Instant Filmstrip',
    isIos: false,
  },
  'ios-light': {
    src: './assets/screenshots/ios-light-grid.webp',
    alt: 'Suzaku iOS Companion in Light mode showing justified reference grid and Liquid Glass floating toolbar',
    title: 'Suzaku iOS · Liquid Glass Light Grid',
    desc: 'Native iPhone & iPad companion paired over LAN or Tailscale with floating Liquid Glass filters.',
    tag: 'iOS · Light Mode · Offline Cache',
    isIos: true,
  },
  'ios-dark': {
    src: './assets/screenshots/ios-dark-grid.webp',
    alt: 'Suzaku iOS Companion in Dark mode showing justified reference grid and Liquid Glass floating toolbar',
    title: 'Suzaku iOS · Liquid Glass Dark Grid',
    desc: 'True obsidian darkroom surfaces for sketching and reviewing reference sets on the go.',
    tag: 'iOS · Dark Mode · Offline Cache',
    isIos: true,
  },
  'ios-viewer': {
    src: './assets/screenshots/ios-dark-viewer.webp',
    alt: 'Suzaku iOS Companion full-screen Dark Viewer with bottom Liquid Glass action bar',
    title: 'Suzaku iOS · Full-Screen Reference Viewer',
    desc: 'Pinch-to-zoom inspection with instant star ratings, favorites, tags, and share sheet.',
    tag: 'iOS · Native Viewer',
    isIos: true,
  },
};

function initToast() {
  const el = document.getElementById('site-toast');
  let timer = null;
  return function showToast(msg) {
    if (!el) return;
    el.textContent = msg;
    el.hidden = false;
    clearTimeout(timer);
    timer = setTimeout(() => {
      el.hidden = true;
    }, 3200);
  };
}

function initHeroAmbient() {
  const canvas = document.getElementById('hero-ambient-canvas');
  const toggleBtn = document.getElementById('hero-motion-toggle');
  if (!(canvas instanceof HTMLCanvasElement)) {
    return createHeroMotionController({ toggleBtn });
  }
  const ctx = canvas.getContext('2d');
  if (!ctx) return createHeroMotionController({ toggleBtn });

  const orbsDark = [
    { x: 0.22, y: 0.24, r: 0.40, vx: 0.00014, vy: 0.00010, color: 'rgba(234, 90, 59, 0.20)' },
    { x: 0.78, y: 0.26, r: 0.36, vx: -0.00012, vy: 0.00012, color: 'rgba(234, 179, 73, 0.13)' },
    { x: 0.50, y: 0.62, r: 0.42, vx: 0.00010, vy: -0.00011, color: 'rgba(180, 42, 24, 0.14)' },
  ];
  const orbsLight = [
    { x: 0.22, y: 0.24, r: 0.42, vx: 0.00014, vy: 0.00010, color: 'rgba(201, 59, 29, 0.12)' },
    { x: 0.78, y: 0.28, r: 0.38, vx: -0.00012, vy: 0.00012, color: 'rgba(217, 155, 55, 0.14)' },
    { x: 0.50, y: 0.64, r: 0.44, vx: 0.00010, vy: -0.00011, color: 'rgba(136, 134, 114, 0.14)' },
  ];

  let w = 0;
  let h = 0;

  function resize() {
    const rect = canvas.getBoundingClientRect();
    const dpr = Math.min(window.devicePixelRatio || 1, 1.5);
    w = Math.max(320, Math.round(rect.width * dpr));
    h = Math.max(260, Math.round(rect.height * dpr));
    canvas.width = w;
    canvas.height = h;
  }

  function draw(t) {
    const isLight = document.documentElement.dataset.pageTheme === 'light';
    const orbs = isLight ? orbsLight : orbsDark;
    ctx.clearRect(0, 0, w, h);
    ctx.fillStyle = isLight ? '#f7f4ee' : '#0c0b0e';
    ctx.fillRect(0, 0, w, h);

    for (let i = 0; i < orbs.length; i++) {
      const o = orbs[i];
      const cx = (o.x + Math.sin(t * o.vx * 5 + i * 1.7) * 0.10) * w;
      const cy = (o.y + Math.cos(t * o.vy * 5 + i * 2.1) * 0.08) * h;
      const rad = o.r * Math.max(w, h);
      const grd = ctx.createRadialGradient(cx, cy, 0, cx, cy, rad);
      grd.addColorStop(0, o.color);
      grd.addColorStop(1, isLight ? 'rgba(247, 244, 238, 0)' : 'rgba(12, 11, 14, 0)');
      ctx.fillStyle = grd;
      ctx.beginPath();
      ctx.arc(cx, cy, rad, 0, Math.PI * 2);
      ctx.fill();
    }
  }

  resize();
  const controller = createHeroMotionController({
    toggleBtn,
    onDraw: draw,
  });

  window.addEventListener(
    'resize',
    () => {
      resize();
      if (controller.isPaused()) draw(0);
    },
    { passive: true },
  );

  window.addEventListener('suzaku:themechange', () => {
    draw(0);
  });

  return controller;
}

export function initHeroStageSwitcher({
  doc = typeof document !== 'undefined' ? document : null,
  win = typeof window !== 'undefined' ? window : null,
} = {}) {
  const wrap = doc?.getElementById?.('hero-stage-img-wrap');
  const label = doc?.getElementById?.('hero-stage-label');
  const buttons = Array.from(doc?.querySelectorAll?.('[data-hero-shot]') || []);
  if (!wrap || buttons.length === 0) return null;

  const activeImg = wrap.querySelector('.hero-shot-active');
  const viewerImg = wrap.querySelector('.hero-shot-override');
  let currentMode = wrap.dataset?.shotMode || 'auto';

  function setHeroShotVariant(variant) {
    if (!activeImg) return;
    const isLight = variant === 'light';
    const nextSrc = isLight ? activeImg.dataset?.srcLight : activeImg.dataset?.srcDark;
    const nextAlt = isLight ? activeImg.dataset?.altLight : activeImg.dataset?.altDark;
    if (nextSrc && activeImg.getAttribute?.('src') !== nextSrc) {
      activeImg.setAttribute('src', nextSrc);
    }
    if (nextAlt && activeImg.getAttribute?.('alt') !== nextAlt) {
      activeImg.setAttribute('alt', nextAlt);
    }
    activeImg.hidden = false;
  }

  function applyMode(mode, { updateLabel = true } = {}) {
    currentMode = mode;
    wrap.dataset.shotMode = mode;
    buttons.forEach((b) => {
      const active = b.getAttribute('data-hero-shot') === mode;
      b.classList?.toggle?.('is-active', active);
      b.setAttribute('aria-pressed', String(active));
    });

    if (mode === 'dark') {
      if (viewerImg) viewerImg.hidden = true;
      setHeroShotVariant('dark');
      if (updateLabel && label) label.textContent = 'Real Suzaku Desktop · Obsidian Studio Dark';
    } else if (mode === 'light') {
      if (viewerImg) viewerImg.hidden = true;
      setHeroShotVariant('light');
      if (updateLabel && label) label.textContent = 'Real Suzaku Desktop · Museum Alabaster Light';
    } else if (mode === 'viewer') {
      if (activeImg) activeImg.hidden = true;
      if (viewerImg) viewerImg.hidden = false;
      if (updateLabel && label) label.textContent = 'Real Suzaku Desktop · Lightbox Viewer + Bottom Filmstrip';
    } else {
      if (viewerImg) viewerImg.hidden = true;
      const pageTheme = doc.documentElement?.dataset?.pageTheme === 'light' ? 'light' : 'dark';
      setHeroShotVariant(pageTheme);
      if (updateLabel && label) label.textContent = 'Real Suzaku Desktop · Studio.library (Auto-matched to theme)';
    }
  }

  buttons.forEach((btn) => {
    btn.addEventListener('click', () => {
      applyMode(btn.getAttribute('data-hero-shot') || 'auto');
    });
  });

  if (win && typeof win.addEventListener === 'function') {
    win.addEventListener('suzaku:themechange', (ev) => {
      if (currentMode !== 'auto') return;
      const theme = ev?.detail?.theme === 'light' ? 'light' : 'dark';
      setHeroShotVariant(theme);
    });
  }

  applyMode(currentMode, { updateLabel: false });
  return { applyMode, getMode: () => currentMode };
}

function initScreenshotShowcase() {
  const tabs = Array.from(document.querySelectorAll('[data-showcase-id]'));
  const img = document.getElementById('showcase-active-img');
  const titleEl = document.getElementById('showcase-meta-title');
  const descEl = document.getElementById('showcase-meta-desc');
  const tagEl = document.getElementById('showcase-meta-tag');
  if (!img || tabs.length === 0) return;

  let userPicked = false;

  function selectShot(id) {
    const item = SHOWCASE_ITEMS[id];
    if (!item) return;
    tabs.forEach((t) => {
      const active = t.getAttribute('data-showcase-id') === id;
      t.classList.toggle('is-active', active);
      t.setAttribute('aria-selected', String(active));
    });
    img.src = item.src;
    img.alt = item.alt;
    img.className = item.isIos ? 'showcase-img-ios' : 'showcase-img-desktop';
    img.width = item.isIos ? 720 : 1920;
    img.height = item.isIos ? 1565 : 1200;
    if (titleEl) titleEl.textContent = item.title;
    if (descEl) descEl.textContent = item.desc;
    if (tagEl) tagEl.textContent = item.tag;
  }

  tabs.forEach((tab) => {
    tab.addEventListener('click', () => {
      userPicked = true;
      selectShot(tab.getAttribute('data-showcase-id'));
    });
  });

  // Sync default showcase shot with active Light/Dark theme until user clicks a specific tab
  const initialTheme = document.documentElement.dataset.pageTheme === 'light' ? 'light' : 'dark';
  selectShot(initialTheme === 'light' ? 'desktop-light' : 'desktop-dark');

  window.addEventListener('suzaku:themechange', (ev) => {
    if (userPicked) return;
    selectShot(ev?.detail?.theme === 'light' ? 'desktop-light' : 'desktop-dark');
  });
}

export function createLazyDemoLoader({
  mountEl,
  loadDemoModule = () => import('./demo-ui.mjs'),
  onToast,
  onError = null,
  IntersectionObserverImpl = typeof IntersectionObserver === 'function'
    ? IntersectionObserver
    : null,
  rootMargin = '300px 0px',
} = {}) {
  let demoPromise = null;
  let demoInstance = null;
  let observer = null;

  function disconnectObserver() {
    if (observer && typeof observer.disconnect === 'function') {
      observer.disconnect();
      observer = null;
    }
  }

  function ensureLoaded() {
    if (!mountEl) return Promise.resolve(null);
    if (demoInstance) return Promise.resolve(demoInstance);
    if (demoPromise) return demoPromise;

    disconnectObserver();
    demoPromise = Promise.resolve()
      .then(() => loadDemoModule())
      .then((mod) => {
        demoInstance = mod.mountSuzakuDemo(mountEl, { onToast });
        return demoInstance;
      })
      .catch((err) => {
        demoPromise = null;
        throw err;
      });
    return demoPromise;
  }

  if (mountEl && typeof IntersectionObserverImpl === 'function') {
    observer = new IntersectionObserverImpl(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          ensureLoaded().catch((err) => {
            if (typeof onError === 'function') onError(err);
          });
        }
      },
      { rootMargin },
    );
    observer.observe(mountEl);
  }

  return {
    ensureLoaded,
    getInstance: () => demoInstance,
    isLoadingOrLoaded: () => demoPromise !== null || demoInstance !== null,
    destroy: disconnectObserver,
  };
}

function bootstrap() {
  initDownload(document, navigator);
  const showToast = initToast();
  initThemeToggle();
  wireMobileNavDrawer();
  void initGitHubStars();
  initScrollReveals();
  initHeroAmbient();
  initHeroStageSwitcher();
  initScreenshotShowcase();

  const mountEl = document.getElementById('suzaku-demo-shell');
  const preview = document.getElementById('demo');
  function reportDemoLoadError() {
    showToast('Could not load Suzaku Interactive Studio. Please reload and try again.');
    if (mountEl) {
      const fallback = mountEl.querySelector('.demo-loading-fallback p');
      if (fallback) {
        fallback.textContent = 'Unable to load Interactive Studio right now. Click Launch to retry.';
      }
    }
  }

  const demoLoader = mountEl
    ? createLazyDemoLoader({
        mountEl,
        // Scrolling past a closed preview shouldn't fetch the demo or its media.
        IntersectionObserverImpl: null,
        onToast: showToast,
        onError: reportDemoLoadError,
      })
    : null;

  async function loadDemoSafely() {
    if (!demoLoader) return null;
    try {
      return await demoLoader.ensureLoaded();
    } catch {
      reportDemoLoadError();
      return null;
    }
  }

  if (preview && demoLoader) {
    const openLinkedPreview = () => {
      if (window.location.hash === '#demo') preview.open = true;
    };
    preview.addEventListener('toggle', () => {
      if (preview.open) void loadDemoSafely();
    });
    window.addEventListener('hashchange', openLinkedPreview);
    openLinkedPreview();
  }

  if (mountEl && demoLoader) {
    mountEl.addEventListener('click', (ev) => {
      if (demoLoader.getInstance()) return;
      const target = ev.target;
      if (target instanceof Element && target.closest('[data-action="load-demo-now"]')) {
        void loadDemoSafely();
      }
    });
    mountEl.addEventListener(
      'focusin',
      () => {
        if (!demoLoader.isLoadingOrLoaded()) {
          void loadDemoSafely();
        }
      },
      { once: true },
    );
  }

  document.querySelectorAll('[data-action="jump-demo"]').forEach((link) => {
    link.addEventListener('click', () => {
      if (preview) preview.open = true;
    });
  });

  document.querySelectorAll('[data-action="launch-fullscreen-demo"]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      const demo = await loadDemoSafely();
      if (demo) demo.runQuickAction('fullscreen');
    });
  });

  document.querySelectorAll('[data-quick-demo]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      const action = btn.getAttribute('data-quick-demo');
      if (!demoLoader || !action) return;
      mountEl?.scrollIntoView({ behavior: 'smooth', block: 'center' });
      const demo = await loadDemoSafely();
      if (demo) {
        demo.runQuickAction(action);
      }
    });
  });

  // Keep the floating control clear of installer links, form fields and footer links.
  const motionButton = document.getElementById('hero-motion-toggle');
  if (motionButton && 'IntersectionObserver' in window) {
    const visible = new Set();
    const observer = new IntersectionObserver(entries => {
      for (const entry of entries) {
        if (entry.isIntersecting) visible.add(entry.target);
        else visible.delete(entry.target);
      }
      motionButton.hidden = visible.size > 0;
    });
    document.querySelectorAll('#downloads, #contact, .site-footer').forEach(el => observer.observe(el));
  }

  document.querySelectorAll('[data-action="copy-package"]').forEach((btn) => {
    const code = btn.closest('.package-command')?.querySelector('code');
    if (!code) return;
    btn.hidden = false;
    btn.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(code.textContent);
        showToast('Copied the install commands.');
      } catch {
        const selection = window.getSelection();
        const range = document.createRange();
        range.selectNodeContents(code);
        selection?.removeAllRanges();
        selection?.addRange(range);
        showToast('Copy the selected commands to your terminal.');
      }
    });
  });

  document.querySelectorAll('[data-action="copy-altstore"]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(ALTSTORE_SOURCE_URL);
        showToast('Copied the iOS source URL. Paste it into your installer.');
      } catch {
        const fallback = document.querySelector('.source-fallback');
        if (fallback) {
          fallback.value = ALTSTORE_SOURCE_URL;
          fallback.hidden = false;
          fallback.focus();
          fallback.select();
        }
        showToast('Select and copy the source URL below the button.');
      }
    });
  });
}

if (typeof document !== 'undefined') {
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', bootstrap);
  } else {
    bootstrap();
  }
}
