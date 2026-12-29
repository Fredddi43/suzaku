/**
 * Shared site chrome for Suzaku pages (index.html, plugins.html, privacy.html):
 * - Light/Dark theme switcher with zero-smear transition suppression & localStorage persistence
 * - Live GitHub star counter with 10-minute sessionStorage cache & silent graceful fallback
 * - Bottom-right "Pause animations" controller respecting prefers-reduced-motion + localStorage
 * - Mobile navigation drawer with Escape + outside-click close & focus restore
 * - Lightweight IntersectionObserver scroll reveals
 */

export const GITHUB_REPO_SLUG = 'Fredddi43/suzaku';
export const GITHUB_REPO_URL = `https://github.com/${GITHUB_REPO_SLUG}`;
export const GITHUB_API_URL = `https://api.github.com/repos/${GITHUB_REPO_SLUG}`;
export const SITE_CANONICAL_ORIGIN = 'https://fredddi43.github.io/suzaku';

const THEME_STORAGE_KEY = 'suzaku-page-theme';
const MOTION_STORAGE_KEY = 'suzaku-motion-paused';
const STARS_CACHE_KEY = 'suzaku-gh-stars-v1';
const STARS_CACHE_TTL_MS = 10 * 60 * 1000;

export function formatStarCount(count) {
  if (typeof count !== 'number' || !Number.isFinite(count) || count < 0) return '';
  if (count >= 10000) return `${(count / 1000).toFixed(0)}k`;
  if (count >= 1000) return `${(count / 1000).toFixed(1).replace(/\.0$/, '')}k`;
  return String(Math.round(count));
}

export function getPreferredTheme({
  storage = typeof localStorage !== 'undefined' ? localStorage : null,
  matchMediaImpl = typeof window !== 'undefined' ? window.matchMedia?.bind(window) : null,
} = {}) {
  try {
    const saved = storage?.getItem?.(THEME_STORAGE_KEY);
    if (saved === 'light' || saved === 'dark') return saved;
  } catch {
    // Ignore storage privacy restrictions
  }
  if (typeof matchMediaImpl === 'function') {
    return matchMediaImpl('(prefers-color-scheme: light)')?.matches ? 'light' : 'dark';
  }
  return 'dark';
}

export function applyPageTheme(
  theme,
  {
    doc = typeof document !== 'undefined' ? document : null,
    win = typeof window !== 'undefined' ? window : null,
    suppressTransitions = false,
  } = {},
) {
  if (!doc?.documentElement) return;
  const resolved = theme === 'light' ? 'light' : 'dark';
  const root = doc.documentElement;

  if (suppressTransitions) {
    root.classList.add('theme-switching');
    // Force style flush so transition suppression takes effect before token swap
    void root.offsetHeight;
  }

  root.dataset.pageTheme = resolved;
  root.style.colorScheme = resolved;

  const metaTheme = doc.querySelector?.('meta[name="theme-color"]');
  if (metaTheme) {
    metaTheme.setAttribute('content', resolved === 'light' ? '#f7f4ee' : '#0c0b0e');
  }

  doc.querySelectorAll?.('[data-brand-icon]').forEach((img) => {
    const nextSrc = resolved === 'light' ? img.dataset?.srcLight : img.dataset?.srcDark;
    if (nextSrc && img.getAttribute?.('src') !== nextSrc) {
      img.setAttribute('src', nextSrc);
    }
    if ('hidden' in img) {
      img.hidden = false;
    }
  });

  doc.querySelectorAll?.('[data-theme-toggle]').forEach((btn) => {
    btn.setAttribute('aria-pressed', String(resolved === 'light'));
    btn.setAttribute(
      'aria-label',
      resolved === 'light' ? 'Switch to dark theme' : 'Switch to light theme',
    );
    btn.setAttribute(
      'title',
      resolved === 'light' ? 'Switch to dark theme' : 'Switch to light theme',
    );
  });

  if (suppressTransitions && typeof win?.requestAnimationFrame === 'function') {
    win.requestAnimationFrame(() => {
      win.requestAnimationFrame(() => {
        root.classList.remove('theme-switching');
      });
    });
  } else if (suppressTransitions) {
    root.classList.remove('theme-switching');
  }

  if (typeof CustomEvent === 'function' && win && typeof win.dispatchEvent === 'function') {
    win.dispatchEvent(new CustomEvent('suzaku:themechange', { detail: { theme: resolved } }));
  }
}

export function initThemeToggle({
  doc = typeof document !== 'undefined' ? document : null,
  win = typeof window !== 'undefined' ? window : null,
  storage = typeof localStorage !== 'undefined' ? localStorage : null,
  matchMediaImpl = typeof window !== 'undefined' ? window.matchMedia?.bind(window) : null,
} = {}) {
  if (!doc?.documentElement) return { getTheme: () => 'dark', setTheme: () => {} };

  const current =
    doc.documentElement.dataset.pageTheme === 'light' ||
    doc.documentElement.dataset.pageTheme === 'dark'
      ? doc.documentElement.dataset.pageTheme
      : getPreferredTheme({ storage, matchMediaImpl });

  applyPageTheme(current, { doc, win, suppressTransitions: false });

  function setTheme(next, { persist = true } = {}) {
    const resolved = next === 'light' ? 'light' : 'dark';
    if (persist) {
      try {
        storage?.setItem?.(THEME_STORAGE_KEY, resolved);
      } catch {
        // Ignore storage restrictions
      }
    }
    applyPageTheme(resolved, { doc, win, suppressTransitions: true });
    return resolved;
  }

  doc.querySelectorAll?.('[data-theme-toggle]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const now = doc.documentElement.dataset.pageTheme === 'light' ? 'dark' : 'light';
      setTheme(now, { persist: true });
    });
  });

  const mq =
    typeof matchMediaImpl === 'function'
      ? matchMediaImpl('(prefers-color-scheme: light)')
      : null;
  if (mq) {
    const onSystemChange = (ev) => {
      try {
        if (storage?.getItem?.(THEME_STORAGE_KEY)) return;
      } catch {
        // Follow system if storage unavailable
      }
      applyPageTheme(ev.matches ? 'light' : 'dark', { doc, win, suppressTransitions: true });
    };
    if (typeof mq.addEventListener === 'function') {
      mq.addEventListener('change', onSystemChange);
    } else if (typeof mq.addListener === 'function') {
      mq.addListener(onSystemChange);
    }
  }

  return {
    getTheme: () => (doc.documentElement.dataset.pageTheme === 'light' ? 'light' : 'dark'),
    setTheme,
  };
}

export async function initGitHubStars({
  doc = typeof document !== 'undefined' ? document : null,
  fetchImpl = typeof fetch === 'function' ? fetch : null,
  storage = typeof sessionStorage !== 'undefined' ? sessionStorage : null,
  now = () => Date.now(),
} = {}) {
  if (!doc) return null;
  const targets = Array.from(doc.querySelectorAll?.('[data-gh-stars]') || []);
  if (targets.length === 0) return null;

  function renderCount(count) {
    const formatted = formatStarCount(count);
    if (!formatted) return;
    const starWord = count === 1 ? 'star' : 'stars';
    for (const el of targets) {
      el.textContent = formatted;
      el.hidden = false;
      const link = el.closest?.('a');
      link?.setAttribute?.('aria-label', `GitHub ${formatted} ${starWord} for Suzaku`);
    }
  }

  try {
    const rawCached = storage?.getItem?.(STARS_CACHE_KEY);
    if (rawCached) {
      const parsed = JSON.parse(rawCached);
      if (
        typeof parsed?.count === 'number' &&
        Number.isFinite(parsed.count) &&
        typeof parsed?.ts === 'number' &&
        now() - parsed.ts < STARS_CACHE_TTL_MS
      ) {
        renderCount(parsed.count);
        return parsed.count;
      }
    }
  } catch {
    // Ignore corrupt or blocked sessionStorage
  }

  if (typeof fetchImpl !== 'function') return null;

  try {
    const res = await fetchImpl(GITHUB_API_URL, {
      headers: { Accept: 'application/vnd.github+json' },
    });
    if (!res?.ok) return null;
    const data = await res.json();
    const count = Number(data?.stargazers_count);
    if (!Number.isFinite(count) || count < 0) return null;
    try {
      storage?.setItem?.(STARS_CACHE_KEY, JSON.stringify({ count, ts: now() }));
    } catch {
      // Ignore storage write failure
    }
    renderCount(count);
    return count;
  } catch {
    return null;
  }
}

export function wireMobileNavDrawer({
  toggleBtn = typeof document !== 'undefined' ? document.getElementById('mobile-nav-toggle') : null,
  drawerEl = typeof document !== 'undefined' ? document.getElementById('mobile-nav-drawer') : null,
  doc = typeof document !== 'undefined' ? document : null,
} = {}) {
  if (!toggleBtn || !drawerEl) return { open: () => {}, close: () => {}, isOpen: () => false };

  let openState = false;

  function setOpen(next, { restoreFocus = false } = {}) {
    openState = Boolean(next);
    drawerEl.hidden = !openState;
    toggleBtn.setAttribute('aria-expanded', String(openState));
    toggleBtn.classList?.toggle?.('is-open', openState);
    if (!openState && restoreFocus && typeof toggleBtn.focus === 'function') {
      toggleBtn.focus();
    }
  }

  toggleBtn.addEventListener('click', () => {
    setOpen(!openState);
  });

  drawerEl.addEventListener('click', (ev) => {
    if (ev.target && typeof ev.target.closest === 'function' && ev.target.closest('a')) {
      setOpen(false);
    }
  });

  if (doc) {
    doc.addEventListener('keydown', (ev) => {
      if (ev.key === 'Escape' && openState) {
        setOpen(false, { restoreFocus: true });
      }
    });
    doc.addEventListener('click', (ev) => {
      if (!openState) return;
      const target = ev.target;
      if (
        typeof drawerEl.contains === 'function' &&
        !drawerEl.contains(target) &&
        typeof toggleBtn.contains === 'function' &&
        !toggleBtn.contains(target)
      ) {
        setOpen(false);
      }
    });
  }

  return {
    open: () => setOpen(true),
    close: (opts) => setOpen(false, opts),
    isOpen: () => openState,
  };
}

export function createHeroMotionController({
  toggleBtn = typeof document !== 'undefined' ? document.getElementById('hero-motion-toggle') : null,
  matchMediaImpl = typeof window !== 'undefined' ? window.matchMedia?.bind(window) : null,
  requestFrame = typeof requestAnimationFrame === 'function' ? requestAnimationFrame : null,
  cancelFrame = typeof cancelAnimationFrame === 'function' ? cancelAnimationFrame : null,
  onDraw = () => {},
  doc = typeof document !== 'undefined' ? document : null,
  storage = typeof localStorage !== 'undefined' ? localStorage : null,
} = {}) {
  const mediaQuery =
    typeof matchMediaImpl === 'function'
      ? matchMediaImpl('(prefers-reduced-motion: reduce)')
      : null;

  let systemReduced = Boolean(mediaQuery?.matches);
  let userPaused = null;
  try {
    const saved = storage?.getItem?.(MOTION_STORAGE_KEY);
    if (saved === 'true') userPaused = true;
    else if (saved === 'false') userPaused = false;
  } catch {
    // Ignore storage restrictions
  }
  let rafId = null;

  function isPaused() {
    return userPaused !== null ? userPaused : systemReduced;
  }

  function updateToggleUi() {
    const paused = isPaused();
    if (doc?.documentElement?.dataset) {
      doc.documentElement.dataset.motionPaused = String(paused);
    }
    if (typeof CustomEvent === 'function' && typeof window !== 'undefined' && typeof window.dispatchEvent === 'function') {
      window.dispatchEvent(new CustomEvent('suzaku:motionchange', { detail: { paused } }));
    }
    if (!toggleBtn) return;
    toggleBtn.setAttribute('aria-pressed', String(paused));
    const labelEl =
      typeof toggleBtn.querySelector === 'function'
        ? toggleBtn.querySelector('[data-motion-label]')
        : null;
    if (labelEl) {
      labelEl.textContent = 'Pause animation';
    } else {
      toggleBtn.textContent = 'Pause animation';
    }
  }

  function stopLoop() {
    if (rafId !== null && typeof cancelFrame === 'function') {
      cancelFrame(rafId);
      rafId = null;
    }
  }

  function startLoop() {
    if (rafId !== null || typeof requestFrame !== 'function') return;
    const loop = (now) => {
      if (isPaused() || doc?.hidden) {
        rafId = null;
        return;
      }
      onDraw(now);
      rafId = requestFrame(loop);
    };
    rafId = requestFrame(loop);
  }

  function syncAnimation() {
    updateToggleUi();
    if (isPaused() || doc?.hidden) {
      stopLoop();
      onDraw(0);
    } else {
      startLoop();
    }
  }

  function toggle() {
    userPaused = !isPaused();
    try {
      storage?.setItem?.(MOTION_STORAGE_KEY, String(userPaused));
    } catch {
      // Ignore storage errors
    }
    syncAnimation();
    return isPaused();
  }

  function handleReducedMotionChange(ev) {
    systemReduced = Boolean(ev?.matches ?? mediaQuery?.matches);
    if (systemReduced) {
      userPaused = null;
      try {
        storage?.removeItem?.(MOTION_STORAGE_KEY);
      } catch {
        // Ignore storage errors
      }
    }
    syncAnimation();
  }

  if (toggleBtn) {
    toggleBtn.addEventListener('click', () => {
      toggle();
    });
  }

  if (mediaQuery) {
    if (typeof mediaQuery.addEventListener === 'function') {
      mediaQuery.addEventListener('change', handleReducedMotionChange);
    } else if (typeof mediaQuery.addListener === 'function') {
      mediaQuery.addListener(handleReducedMotionChange);
    }
  }

  if (doc) {
    doc.addEventListener('visibilitychange', () => {
      syncAnimation();
    });
  }

  syncAnimation();

  return {
    isPaused,
    toggle,
    syncAnimation,
    handleReducedMotionChange,
    destroy: () => {
      stopLoop();
      if (mediaQuery) {
        if (typeof mediaQuery.removeEventListener === 'function') {
          mediaQuery.removeEventListener('change', handleReducedMotionChange);
        } else if (typeof mediaQuery.removeListener === 'function') {
          mediaQuery.removeListener(handleReducedMotionChange);
        }
      }
    },
  };
}

export function initScrollReveals({
  doc = typeof document !== 'undefined' ? document : null,
  IntersectionObserverImpl = typeof IntersectionObserver === 'function'
    ? IntersectionObserver
    : null,
} = {}) {
  if (!doc) return;
  const els = Array.from(doc.querySelectorAll?.('[data-reveal]') || []);
  if (els.length === 0) return;

  if (typeof IntersectionObserverImpl !== 'function') {
    els.forEach((el) => el.classList.add('is-revealed'));
    return;
  }

  const io = new IntersectionObserverImpl(
    (entries) => {
      for (const entry of entries) {
        if (entry.isIntersecting) {
          entry.target.classList.add('is-revealed');
          io.unobserve(entry.target);
        }
      }
    },
    { threshold: 0.08, rootMargin: '0px 0px -40px 0px' },
  );

  els.forEach((el) => io.observe(el));
}

export function initSharedSiteChrome({ enableMotionController = true } = {}) {
  const theme = initThemeToggle();
  wireMobileNavDrawer();
  void initGitHubStars();
  initScrollReveals();
  const motion = enableMotionController ? createHeroMotionController() : null;
  return { theme, motion };
}
