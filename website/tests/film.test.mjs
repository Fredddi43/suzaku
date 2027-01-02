import assert from 'node:assert/strict';
import test from 'node:test';

import { initClips, initFilm } from '../src/landing.mjs';

function createClassList(initial = []) {
  const set = new Set(initial);
  return {
    add: (...names) => names.forEach((n) => set.add(n)),
    remove: (...names) => names.forEach((n) => set.delete(n)),
    toggle: (name, force) => {
      if (force === undefined) {
        if (set.has(name)) {
          set.delete(name);
          return false;
        }
        set.add(name);
        return true;
      }
      if (force) set.add(name);
      else set.delete(name);
      return Boolean(force);
    },
    contains: (name) => set.has(name),
  };
}

function createFakeDom({ tall = false, playBehavior = () => Promise.resolve() } = {}) {
  const doc = { activeElement: null, fullscreenElement: null, exitFullscreenCalls: 0 };
  doc.exitFullscreen = async () => {
    doc.exitFullscreenCalls += 1;
    doc.fullscreenElement = null;
  };

  class FakeElement {
    constructor(tag) {
      this.tagName = tag.toUpperCase();
      this.attrs = new Map();
      this.dataset = {};
      this.children = [];
      this.parentElement = null;
      this.listeners = new Map();
      this.classList = createClassList();
      this.hidden = false;
      this.textContent = '';
      this.tabIndex = 0;
      this.isConnected = false;
    }

    getAttribute(name) {
      return this.attrs.has(name) ? this.attrs.get(name) : null;
    }

    setAttribute(name, value) {
      this.attrs.set(name, String(value));
    }

    removeAttribute(name) {
      this.attrs.delete(name);
    }

    appendChild(child) {
      child.parentElement = this;
      child.isConnected = this.isConnected;
      this.children.push(child);
      return child;
    }

    after(node) {
      if (!this.parentElement) throw new Error('Cannot insert after disconnected node');
      const idx = this.parentElement.children.indexOf(this);
      node.parentElement = this.parentElement;
      node.isConnected = this.parentElement.isConnected;
      this.parentElement.children.splice(idx + 1, 0, node);
    }

    replaceWith(node) {
      if (!this.parentElement) throw new Error('Cannot replace disconnected node');
      const idx = this.parentElement.children.indexOf(this);
      node.parentElement = this.parentElement;
      node.isConnected = this.parentElement.isConnected;
      this.parentElement.children.splice(idx, 1, node);
      this.parentElement = null;
      this.isConnected = false;
    }

    remove() {
      if (!this.parentElement) return;
      const idx = this.parentElement.children.indexOf(this);
      if (idx >= 0) this.parentElement.children.splice(idx, 1);
      this.parentElement = null;
      this.isConnected = false;
    }

    contains(node) {
      if (node === this) return true;
      return this.children.some((c) => c.contains(node));
    }

    querySelectorAll(selector) {
      const tag = selector.toUpperCase();
      const out = [];
      for (const child of this.children) {
        if (child.tagName === tag) out.push(child);
        out.push(...child.querySelectorAll(selector));
      }
      return out;
    }

    querySelector(selector) {
      return this.querySelectorAll(selector)[0] ?? null;
    }

    addEventListener(type, fn, opts) {
      if (!this.listeners.has(type)) this.listeners.set(type, []);
      this.listeners.get(type).push({ fn, once: Boolean(opts?.once) });
    }

    dispatchEvent(type, event = {}) {
      const list = [...(this.listeners.get(type) ?? [])];
      for (const entry of list) {
        if (entry.once) {
          const arr = this.listeners.get(type);
          const i = arr.indexOf(entry);
          if (i >= 0) arr.splice(i, 1);
        }
        entry.fn(event);
      }
    }

    focus() {
      doc.activeElement = this;
    }
  }

  const createdVideos = [];
  const srcAssertions = [];

  class FakeVideoElement extends FakeElement {
    constructor() {
      super('video');
      this.controls = false;
      this.muted = false;
      this.volume = 1;
      this.playsInline = false;
      this.poster = '';
      this.currentTime = 0;
      this._src = '';
      this.playCalls = 0;
      this.pauseCalls = 0;
      this.loadCalls = 0;
      createdVideos.push(this);
    }

    get src() {
      return this._src;
    }

    set src(value) {
      srcAssertions.push({
        video: this,
        value,
        isConnected: this.isConnected,
        playsInline: this.playsInline,
        hasPlaysinlineAttr: this.getAttribute('playsinline') === '',
        controls: this.controls,
        muted: this.muted,
        trackCount: this.querySelectorAll('track').length,
      });
      this._src = value;
      this.setAttribute('src', value);
    }

    play() {
      this.playCalls += 1;
      return playBehavior(this);
    }

    pause() {
      this.pauseCalls += 1;
    }

    load() {
      this.loadCalls += 1;
    }
  }

  const frame = new FakeElement('div');
  frame.isConnected = true;

  const initialVideo = new FakeVideoElement();
  initialVideo.id = 'film-video';
  initialVideo.setAttribute('src', './assets/film/film.mp4');
  initialVideo.setAttribute('poster', './assets/film/poster.webp');
  initialVideo.setAttribute('width', '1920');
  initialVideo.setAttribute('height', '1080');
  initialVideo.setAttribute('aria-labelledby', 'film-heading');
  initialVideo.dataset.srcTall = './assets/film/film-vertical.mp4';
  initialVideo.dataset.posterTall = './assets/film/poster-vertical.webp';

  const initialTrack = new FakeElement('track');
  initialTrack.setAttribute('kind', 'captions');
  initialTrack.setAttribute('srclang', 'en');
  initialTrack.setAttribute('label', 'English');
  initialTrack.setAttribute('src', './assets/film/film.en.vtt');
  initialVideo.appendChild(initialTrack);

  const playBtn = new FakeElement('button');
  playBtn.id = 'film-play';
  playBtn.hidden = true;

  const heroPlayLink = new FakeElement('a');
  frame.appendChild(initialVideo);
  frame.appendChild(playBtn);

  doc.createElement = (tag) => (tag === 'video' ? new FakeVideoElement() : new FakeElement(tag));
  doc.getElementById = (id) => {
    if (id === 'film-video') return frame.children.find((c) => c.id === 'film-video') ?? null;
    if (id === 'film-play') return playBtn;
    return null;
  };
  doc.querySelectorAll = (sel) => (sel === '[data-play-film]' ? [heroPlayLink] : []);

  const mqListeners = [];
  const winListeners = new Map();
  let tallMatches = tall;
  const win = {
    matchMedia: () => ({
      get matches() {
        return tallMatches;
      },
      addEventListener: (_type, fn) => mqListeners.push(fn),
    }),
    addEventListener: (type, fn) => {
      if (!winListeners.has(type)) winListeners.set(type, []);
      winListeners.get(type).push(fn);
    },
    dispatchEvent: (type) => {
      for (const fn of winListeners.get(type) ?? []) fn();
    },
  };

  return {
    doc,
    win,
    frame,
    playBtn,
    heroPlayLink,
    createdVideos,
    srcAssertions,
    FakeElement,
    FakeVideoElement,
    setTall(next) {
      tallMatches = next;
      for (const fn of mqListeners) fn({ matches: next });
    },
  };
}

const flush = async (check) => {
  for (let i = 0; i < 40; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 5));
    if (!check || check()) return;
  }
};

test('film mounts a connected inline player before setting src and attaches captions only on playing', () => {
  const env = createFakeDom({ tall: true });
  const film = initFilm({ doc: env.doc, win: env.win });

  // Before play: poster img is shown, static video was removed so WebKit does not preload tracks.
  assert.equal(film.getVideo(), null);
  assert.equal(env.playBtn.hidden, false);
  assert.equal(env.frame.classList.contains('is-tall'), true);
  const posterImg = env.frame.children.find((c) => c.tagName === 'IMG');
  assert.ok(posterImg);
  assert.equal(posterImg.getAttribute('src'), './assets/film/poster-vertical.webp');

  // Switch to landscape before playing updates poster without creating a <video>.
  env.setTall(false);
  assert.equal(env.frame.classList.contains('is-tall'), false);
  assert.equal(posterImg.getAttribute('src'), './assets/film/poster.webp');

  // Switch back to portrait and click play.
  env.setTall(true);
  env.playBtn.dispatchEvent('click');

  const v = film.getVideo();
  assert.ok(v);
  assert.equal(env.playBtn.hidden, true);
  assert.equal(env.frame.classList.contains('is-playing'), true);
  assert.equal(env.srcAssertions.length, 1);
  assert.deepEqual(
    {
      value: env.srcAssertions[0].value,
      isConnected: env.srcAssertions[0].isConnected,
      playsInline: env.srcAssertions[0].playsInline,
      hasPlaysinlineAttr: env.srcAssertions[0].hasPlaysinlineAttr,
      controls: env.srcAssertions[0].controls,
      muted: env.srcAssertions[0].muted,
      trackCount: env.srcAssertions[0].trackCount,
    },
    {
      value: './assets/film/film-vertical.mp4',
      isConnected: true,
      playsInline: true,
      hasPlaysinlineAttr: true,
      controls: true,
      muted: false,
      trackCount: 0,
    },
  );
  assert.equal(v.querySelectorAll('track').length, 0, 'no captions track before playback starts');

  // Captions attach once playback begins.
  v.dispatchEvent('playing');
  const tracks = v.querySelectorAll('track');
  assert.equal(tracks.length, 1);
  assert.equal(tracks[0].getAttribute('kind'), 'captions');
  assert.equal(tracks[0].getAttribute('srclang'), 'en');
  assert.equal(tracks[0].getAttribute('src'), './assets/film/film.en.vtt');

  // Second playing event does not duplicate tracks.
  v.dispatchEvent('playing');
  assert.equal(v.querySelectorAll('track').length, 1);
});

test('film recovers once from a mobile Safari error with a plain-GET blob in a fresh player, then returns to cover on second error', async () => {
  const fetches = [];
  const revoked = [];
  const env = createFakeDom({ tall: true });
  const film = initFilm({
    doc: env.doc,
    win: env.win,
    fetchImpl: async (url, init) => {
      fetches.push({ url, cache: init?.cache });
      return new Response(new Blob(['mp4-bytes'], { type: 'video/mp4' }), { status: 200 });
    },
    urlImpl: {
      createObjectURL: () => 'blob:suzaku-film',
      revokeObjectURL: (url) => revoked.push(url),
    },
  });

  env.playBtn.dispatchEvent('click');
  const first = film.getVideo();
  assert.equal(env.doc.activeElement, first);

  // First playback fails on Safari range request.
  first.dispatchEvent('error');
  await flush(() => film.getVideo() !== first);

  const replacement = film.getVideo();
  assert.ok(replacement);
  assert.notEqual(replacement, first, 'failed player must be replaced with a fresh <video>');
  assert.equal(first.isConnected, false);
  assert.equal(replacement.isConnected, true);
  assert.equal(replacement.src, 'blob:suzaku-film');
  assert.equal(replacement.playCalls, 1);
  assert.equal(env.doc.activeElement, replacement, 'focus stays on the replacement player');
  assert.deepEqual(fetches, [{ url: './assets/film/film-vertical.mp4', cache: 'no-store' }]);
  assert.equal(env.srcAssertions[1].isConnected, true);
  assert.equal(env.srcAssertions[1].playsInline, true);
  assert.equal(env.srcAssertions[1].trackCount, 0);

  // Playing the recovered blob attaches captions.
  replacement.dispatchEvent('playing');
  assert.equal(replacement.querySelectorAll('track').length, 1);

  // If the recovered player also errors, return cleanly to the poster and revoke the blob.
  replacement.dispatchEvent('error');
  await flush();
  assert.equal(film.getVideo(), null);
  assert.equal(env.playBtn.hidden, false);
  assert.equal(env.frame.classList.contains('is-playing'), false);
  assert.equal(env.doc.activeElement, env.playBtn, 'focus returns to the play button');
  assert.deepEqual(revoked, ['blob:suzaku-film']);
  assert.equal(fetches.length, 1, 'must not retry fetch more than once');
});

test('film recovers from NotSupportedError on play() and keeps the valid local player if gesture expired', async () => {
  let attempt = 0;
  const fetches = [];
  const env = createFakeDom({
    tall: false,
    playBehavior: async () => {
      attempt += 1;
      if (attempt === 1) {
        const err = new Error('The operation is not supported.');
        err.name = 'NotSupportedError';
        throw err;
      }
      const err = new Error('NotAllowedError');
      err.name = 'NotAllowedError';
      throw err;
    },
  });

  const film = initFilm({
    doc: env.doc,
    win: env.win,
    fetchImpl: async (url) => {
      fetches.push(url);
      return new Response(new Blob(['mp4-bytes'], { type: 'video/mp4' }), { status: 200 });
    },
    urlImpl: {
      createObjectURL: () => 'blob:suzaku-wide',
      revokeObjectURL: () => {},
    },
  });

  env.heroPlayLink.dispatchEvent('click');
  await flush(() => film.getVideo()?.src === 'blob:suzaku-wide');

  const replacement = film.getVideo();
  assert.ok(replacement);
  assert.deepEqual(fetches, ['./assets/film/film.mp4']);
  assert.equal(replacement.src, 'blob:suzaku-wide');
  assert.equal(replacement.controls, true);
  assert.equal(env.frame.classList.contains('is-playing'), true);
});

test('film returns to cover when recovery fetch returns non-mp4 or HTTP error', async () => {
  const env = createFakeDom({ tall: true });
  const film = initFilm({
    doc: env.doc,
    win: env.win,
    fetchImpl: async () => new Response('<html>error</html>', { status: 200, headers: { 'content-type': 'text/html' } }),
    urlImpl: {
      createObjectURL: () => {
        throw new Error('should not create blob URL for HTML');
      },
      revokeObjectURL: () => {},
    },
  });

  env.playBtn.dispatchEvent('click');
  const first = film.getVideo();
  first.dispatchEvent('error');
  await flush(() => film.getVideo() === null);

  assert.equal(film.getVideo(), null);
  assert.equal(env.playBtn.hidden, false);
  assert.equal(env.doc.activeElement, env.playBtn);
});

test('clips recover from Safari media errors with a plain-GET blob in a fresh muted inline player', async () => {
  const env = createFakeDom();
  const figure = new env.FakeElement('figure');
  figure.isConnected = true;

  const clipVideo = new env.FakeVideoElement();
  clipVideo.setAttribute('src', './assets/app/search.mp4');
  clipVideo.setAttribute('poster', './assets/app/search.webp');
  clipVideo.setAttribute('width', '1600');
  clipVideo.setAttribute('height', '900');
  clipVideo.setAttribute('aria-label', 'Search demo');
  clipVideo.muted = true;
  clipVideo.playsInline = true;

  const button = new env.FakeElement('button');
  button.textContent = 'Play clip';

  figure.appendChild(clipVideo);
  figure.appendChild(button);
  figure.querySelector = (sel) => (sel === 'video' ? figure.children.find((c) => c.tagName === 'VIDEO') : button);

  const observed = [];
  let observerCb = null;
  class FakeObserver {
    constructor(cb) {
      observerCb = cb;
    }
    observe(target) {
      observed.push(target);
    }
    unobserve() {}
  }

  const fetches = [];
  const doc = {
    createElement: env.doc.createElement,
    querySelectorAll: (sel) => (sel === '[data-clip]' ? [figure] : []),
  };

  initClips(
    { isPaused: () => false },
    {
      doc,
      win: env.win,
      fetchImpl: async (url, init) => {
        fetches.push({ url, cache: init?.cache });
        return new Response(new Blob(['clip-mp4'], { type: 'video/mp4' }), { status: 200 });
      },
      urlImpl: {
        createObjectURL: () => 'blob:suzaku-clip',
        revokeObjectURL: () => {},
      },
      IntersectionObserverImpl: FakeObserver,
    },
  );

  assert.deepEqual(observed, [clipVideo]);
  observerCb([{ isIntersecting: true, target: clipVideo }]);
  assert.equal(clipVideo.playCalls, 1);

  clipVideo.dispatchEvent('error');
  await flush(() => figure.children.some((c) => c.tagName === 'VIDEO' && c !== clipVideo));

  const replacement = figure.children.find((c) => c.tagName === 'VIDEO');
  assert.ok(replacement);
  assert.notEqual(replacement, clipVideo);
  assert.equal(replacement.src, 'blob:suzaku-clip');
  assert.equal(replacement.muted, true);
  assert.equal(replacement.playsInline, true);
  assert.equal(replacement.playCalls, 1);
  assert.deepEqual(fetches, [{ url: './assets/app/search.mp4', cache: 'no-store' }]);

  replacement.dispatchEvent('play');
  assert.equal(button.textContent, 'Replay clip');

  button.dispatchEvent('click');
  assert.equal(replacement.currentTime, 0);
  assert.equal(replacement.playCalls, 2);
});
