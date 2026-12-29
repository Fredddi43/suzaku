import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import vm from "node:vm";

test("Alt+right-click saves media behind a cover and leaves other context menus alone", async () => {
  class Element {
    constructor(tagName) { this.tagName = tagName; }
    closest() { return null; }
    getAttribute() { return null; }
  }
  const cover = new Element("DIV");
  const image = Object.assign(new Element("IMG"), { currentSrc: "https://example.org/photo.png" });
  let hits = [cover, image];
  let contextMenu;
  let settingsChanged;
  const saves = [];
  const sandbox = {
    Element,
    window: { location: { href: "https://example.org/" } },
    document: {
      addEventListener(type, callback) { if (type === "contextmenu") contextMenu = callback; },
      elementsFromPoint: () => hits,
    },
    browser: {
      storage: { onChanged: { addListener(fn) { settingsChanged = fn; } } },
      runtime: {
        getURL: () => "",
        onMessage: { addListener() {} },
        sendMessage(message) {
          if (message.type === "suzaku:save-media") {
            saves.push(message.payload);
            return new Promise(() => {}); // Stop at the worker boundary, before the toast.
          }
          return Promise.resolve({ ok: true });
        },
      },
    },
  };
  vm.runInNewContext(fs.readFileSync(new URL("../content.js", import.meta.url), "utf8"), sandbox);
  function click(overrides = {}) {
    let prevented = false;
    contextMenu({
      isTrusted: true, button: 2, altKey: true, clientX: 10, clientY: 20,
      target: cover, composedPath: () => [cover],
      preventDefault() { prevented = true; }, stopPropagation() {},
      ...overrides,
    });
    return prevented;
  }
  for (const override of [
    { altKey: false }, { button: 0 }, { isTrusted: false }, { ctrlKey: true },
    { metaKey: true }, { shiftKey: true }, { target: new Element("INPUT") },
    { composedPath: () => [new Element("TEXTAREA"), cover] },
  ]) assert.equal(click(override), false);
  assert.equal(click(), true);
  settingsChanged({ altRightClickSave: { newValue: false } }, "local");
  assert.equal(click(), false);
  settingsChanged({ altRightClickSave: { newValue: true } }, "local");
  hits = [cover];
  assert.equal(click(), false);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(saves.length, 1);
  assert.equal(saves[0].url, image.currentSrc);
});

test("Firefox command updates and resets leave native bookmark and batch overrides intact", async () => {
  let listener;
  const updates = [];
  const resets = [];
  const previous = globalThis.browser;
  globalThis.browser = {
    runtime: {
      onInstalled: { addListener() {} },
      onMessage: { addListener(fn) { listener = fn; } },
    },
    commands: {
      async update(change) { updates.push(change); },
      async reset(name) { resets.push(name); },
      async getAll() { return [{ name: "capture-area", shortcut: "Alt+8" }]; },
    },
  };
  try {
    await import("../background.js");
    const send = message => new Promise(resolve => listener(message, {}, resolve));
    const change = { type: "suzaku:update-command", name: "capture-area", shortcut: "Alt+8" };
    assert.equal((await send(change)).commands["capture-area"], "Alt+8");
    assert.equal((await send({ ...change, name: "save-bookmark" })).ok, false);
    assert.deepEqual(updates, [{ name: "capture-area", shortcut: "Alt+8" }]);
    assert.equal((await send({ type: "suzaku:reset-commands" })).ok, true);
    assert.deepEqual(resets, ["capture-area", "capture-visible", "capture-page"]);
  } finally {
    if (previous === undefined) delete globalThis.browser;
    else globalThis.browser = previous;
  }
});

test("Alt+right-click resolves relative and protocol-relative lazy URLs and ignores junk data-src (H1, M2)", async () => {
  class Element {
    constructor(tagName, attrs = {}) {
      this.tagName = tagName;
      this._attrs = attrs;
    }
    closest() { return null; }
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(this._attrs, name) ? this._attrs[name] : null;
    }
  }
  const relImg = Object.assign(
    new Element("IMG", { "data-original": "/uploads/full.png" }),
    { currentSrc: "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7" },
  );
  const protoRelImg = Object.assign(
    new Element("IMG", { "data-src": "//cdn.example.org/art/hd.webp" }),
    { currentSrc: "https://example.org/lqip.jpg" },
  );
  const junkLazyImg = Object.assign(
    new Element("IMG", { "data-src": "photo-123" }),
    { currentSrc: "https://example.org/fallback.jpg" },
  );

  let currentHit = relImg;
  let contextMenu;
  const saves = [];
  const sandbox = {
    Element,
    URL,
    window: { location: { href: "https://example.org/posts/42" } },
    document: {
      baseURI: "https://example.org/posts/42",
      addEventListener(type, callback) { if (type === "contextmenu") contextMenu = callback; },
      elementsFromPoint: () => [currentHit],
    },
    browser: {
      storage: { onChanged: { addListener() {} } },
      runtime: {
        getURL: () => "",
        onMessage: { addListener() {} },
        sendMessage(message) {
          if (message.type === "suzaku:save-media") {
            saves.push(message.payload);
            return new Promise(() => {});
          }
          return Promise.resolve({ ok: true });
        },
      },
    },
  };
  vm.runInNewContext(fs.readFileSync(new URL("../content.js", import.meta.url), "utf8"), sandbox);

  const fire = (target) => {
    currentHit = target;
    let prevented = false;
    contextMenu({
      isTrusted: true,
      button: 2,
      altKey: true,
      clientX: 12,
      clientY: 12,
      target,
      composedPath: () => [target],
      preventDefault() { prevented = true; },
      stopPropagation() {},
    });
    return prevented;
  };

  assert.equal(fire(relImg), true);
  assert.equal(fire(protoRelImg), true);
  assert.equal(fire(junkLazyImg), true);
  await new Promise((r) => setImmediate(r));

  assert.deepEqual(
    saves.map((s) => s.url),
    [
      "https://example.org/uploads/full.png",
      "https://cdn.example.org/art/hd.webp",
      "https://example.org/fallback.jpg",
    ],
  );
});
