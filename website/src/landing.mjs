/**
 * Landing page: the live phoenix, the film, the app clips, the theme comparison
 * and the download suggestion. Everything here adds to markup that works without it.
 */

import {
  SITE_CANONICAL_ORIGIN,
  createHeroMotionController,
  initGitHubStars,
  initThemeToggle,
  wireMobileNavDrawer,
} from './site-chrome.mjs';
import { createPhoenix } from './phoenix.mjs';

export { createHeroMotionController, wireMobileNavDrawer };

const ALTSTORE_SOURCE_URL = `${SITE_CANONICAL_ORIGIN}/altstore-source.json`;

// Suggest a file locally. A browser can obscure its architecture, so keep the
// requirements visible and leave every platform accessible without JavaScript.
export function suggestedDownload({ platform = '', userAgent = '', maxTouchPoints = 0 }) {
  const device = `${platform} ${userAgent}`;
  if (/CrOS|Windows Phone/i.test(device)) return null;
  if (/iPhone|iPad|iPod/i.test(device) || (/Mac/i.test(platform) && maxTouchPoints > 1)) {
    return ['ios', 'iPhone & iPad', 'iOS 16 or newer. $3.99 in the US, or free as an IPA below.'];
  }
  if (/Android/i.test(device)) {
    return ['android', 'Android', 'Android 8.0 or newer, ARM64 APK'];
  }
  if (/Windows|Win32|Win64/i.test(device)) {
    return ['windows', 'Windows', 'Windows 10 or 11, x64. Signed by Microsoft.'];
  }
  if (/Macintosh|MacIntel|Mac OS X/i.test(device)) {
    return ['macos', 'macOS', 'Apple Silicon, macOS 13 or newer, DMG'];
  }
  if (/Linux/i.test(device)) {
    if (/aarch64|arm64/i.test(device)) return ['linux-arm-appimage', 'Linux', 'ARM64 AppImage, glibc 2.35 or newer'];
    if (/x86_64|amd64/i.test(device)) return ['linux-appimage', 'Linux', 'x64 AppImage, glibc 2.35 or newer'];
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
    // The full list keeps its explicit x64 and ARM64 choices.
    for (const icon of doc.querySelectorAll('.hero-platforms .linux')) {
      const download = icon.closest('a');
      download.href = url;
      download.setAttribute('aria-label', 'Download for Linux (ARM64 AppImage)');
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

const clamp = (n, low = 0, high = 1) => Math.min(high, Math.max(low, n));

function initToast() {
  const el = document.getElementById('site-toast');
  let timer = null;
  return function showToast(msg) {
    if (!el) return;
    el.textContent = msg;
    clearTimeout(timer);
    timer = setTimeout(() => {
      el.textContent = '';
    }, 4000);
  };
}

function initPhoenix() {
  const canvas = document.getElementById('phoenix');
  const toggleBtn = document.getElementById('hero-motion-toggle');
  const hero = canvas?.closest('.hero');
  if (!hero) return createHeroMotionController({ toggleBtn });

  const art = canvas.parentElement;
  const FORM_MS = 2600;
  let bird = null;
  let onScreen = true;
  let last = 0;
  let clock = 0;
  let formed = 0;
  let slowFrames = 0;
  let scatter = 0;
  let lens = 0;
  let aim = [0, 0, 0];
  const pointer = [0, 0];

  function frame(now) {
    if (!bird) return;
    if (!now) {
      // Paused: one still frame of the finished bird.
      last = 0;
      formed = FORM_MS;
      bird.draw({ time: clock / 1000 });
      return;
    }
    const gap = last ? now - last : 16;
    last = now;
    if (!onScreen || slowFrames > 40) return;
    // A machine that cannot keep up gets the finished bird, held still.
    if (formed >= FORM_MS) slowFrames = gap > 90 ? slowFrames + 1 : 0;
    const step = Math.min(gap, 100);
    clock += step;
    formed += step;
    const ease = 1 - Math.exp(-step / 110);
    scatter += (clamp(window.scrollY / hero.offsetHeight * 2.4 - 0.08) - scatter) * ease;
    lens += (aim[2] - lens) * ease;
    pointer[0] += (aim[0] - pointer[0]) * ease;
    pointer[1] += (aim[1] - pointer[1]) * ease;
    bird.draw({ time: clock / 1000, form: clamp(formed / FORM_MS), scatter, pointer, lens });
  }

  const controller = createHeroMotionController({ toggleBtn, onDraw: frame });

  const showStill = () => {
    bird = null;
    art.classList.add('is-still');
  };
  canvas.addEventListener('webglcontextlost', showStill);
  createPhoenix(canvas, { isPaper: () => document.documentElement.dataset.pageTheme === 'light' })
    .then((made) => {
      if (!made) return showStill();
      bird = made;
      if (controller.isPaused()) frame(0);
    })
    .catch(showStill);

  hero.addEventListener('pointermove', (ev) => {
    if (ev.pointerType === 'touch') return;
    const box = canvas.getBoundingClientRect();
    const next = [(ev.clientX - box.left) / box.width * 2 - 1, 1 - (ev.clientY - box.top) / box.height * 2];
    if (lens < 0.05) pointer.splice(0, 2, ...next);
    aim = [...next, 1];
  }, { passive: true });
  hero.addEventListener('pointerleave', () => { aim[2] = 0; });

  new IntersectionObserver(([entry]) => { onScreen = entry.isIntersecting; }).observe(hero);
  const redraw = () => {
    if (controller.isPaused() || slowFrames > 40) frame(0);
  };
  window.addEventListener('resize', redraw, { passive: true });
  window.addEventListener('suzaku:themechange', redraw);
  return controller;
}

function initFilm() {
  const video = document.getElementById('film-video');
  const play = document.getElementById('film-play');
  if (!video || !play) return;
  const frame = video.parentElement;
  const wide = { src: video.getAttribute('src'), poster: video.getAttribute('poster') };
  const upright = window.matchMedia('(max-aspect-ratio: 4/5)');

  function pickCut() {
    if (frame.classList.contains('is-playing')) return;
    const tall = upright.matches;
    frame.classList.toggle('is-tall', tall);
    const src = tall ? video.dataset.srcTall : wide.src;
    if (video.getAttribute('src') === src) return;
    video.poster = tall ? video.dataset.posterTall : wide.poster;
    video.src = src;
  }

  function showCover() {
    frame.classList.remove('is-playing');
    video.controls = false;
    play.hidden = false;
    pickCut();
  }

  function start() {
    pickCut();
    frame.classList.add('is-playing');
    video.controls = true;
    play.hidden = true;
    video.focus({ preventScroll: true });
    video.play().catch(() => {});
  }

  showCover();
  upright.addEventListener('change', pickCut);
  play.addEventListener('click', start);
  video.addEventListener('ended', () => {
    if (document.fullscreenElement) void document.exitFullscreen().catch(() => {});
    video.load();
    showCover();
  });
  document.querySelectorAll('[data-play-film]').forEach((link) => link.addEventListener('click', start));
}

// Each clip is shorter than five seconds and plays once when it comes into view.
function initClips(motion) {
  const observer = new IntersectionObserver((entries) => {
    for (const { isIntersecting, target } of entries) {
      if (!isIntersecting || motion.isPaused()) continue;
      observer.unobserve(target);
      void target.play().catch(() => {});
    }
  }, { threshold: 0.65 });

  for (const clip of document.querySelectorAll('[data-clip]')) {
    const video = clip.querySelector('video');
    const button = clip.querySelector('[data-clip-play]');
    observer.observe(video);
    video.addEventListener('play', () => { button.textContent = 'Replay clip'; });
    button.addEventListener('click', () => {
      observer.unobserve(video);
      video.currentTime = 0;
      void video.play().catch(() => {});
    });
  }
}

function initCompare() {
  const box = document.querySelector('[data-compare]');
  const range = box?.querySelector('input');
  if (!range) return;
  const show = () => box.style.setProperty('--split', `${range.value}%`);
  const follow = (ev) => {
    const rect = box.getBoundingClientRect();
    range.value = clamp((ev.clientX - rect.left) / rect.width) * 100;
    show();
  };
  range.addEventListener('input', show);
  box.addEventListener('pointerdown', (ev) => {
    if (ev.button) return;
    box.setPointerCapture(ev.pointerId);
    follow(ev);
  });
  box.addEventListener('pointermove', (ev) => {
    if (box.hasPointerCapture(ev.pointerId)) follow(ev);
  });
  show();
}

// Links such as #flatpak point at closed install instructions.
function openLinkedInstructions() {
  const target = document.getElementById(window.location.hash.slice(1));
  if (target instanceof HTMLDetailsElement) {
    target.open = true;
    target.scrollIntoView();
  }
}

function bootstrap() {
  initDownload(document, navigator);
  const showToast = initToast();
  initThemeToggle();
  wireMobileNavDrawer();
  void initGitHubStars();
  const motion = initPhoenix();
  initFilm();
  initClips(motion);
  initCompare();
  openLinkedInstructions();
  window.addEventListener('hashchange', openLinkedInstructions);

  document.querySelectorAll('[data-action="copy-package"]').forEach((btn) => {
    const code = btn.closest('.command')?.querySelector('code');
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
