import assert from "node:assert/strict";
import test from "node:test";

import { createContextMenuItem, removeAllContextMenus } from "../lib/webext.js";

test("removeAllContextMenus and createContextMenuItem handle callback-only Chrome 121-122 APIs and consume lastError", async () => {
  const events = [];
  let lastErrorReads = 0;
  const runtime = {
    get lastError() {
      lastErrorReads += 1;
      return { message: "Cannot create item with duplicate id" };
    },
  };
  const chromeMenus = {
    removeAll(callback) {
      events.push("removeAll:start");
      assert.equal(typeof callback, "function", "callback must be passed on chrome.*");
      setTimeout(() => {
        events.push("removeAll:done");
        callback();
      }, 5);
      // Chrome 121-122 returns undefined in callback mode.
      return undefined;
    },
    create(def, callback) {
      events.push(`create:${def.id}`);
      assert.equal(typeof callback, "function", "callback must be passed to consume lastError");
      setTimeout(() => callback(), 5);
      return def.id;
    },
  };

  await removeAllContextMenus(chromeMenus, runtime);
  await createContextMenuItem({ id: "suzaku-save-image", title: "Save" }, chromeMenus, runtime);

  assert.deepEqual(events, ["removeAll:start", "removeAll:done", "create:suzaku-save-image"]);
  assert.equal(lastErrorReads, 2, "runtime.lastError must be read in both callbacks");
});

test("removeAllContextMenus and createContextMenuItem handle Promise-only browser.* APIs", async () => {
  const events = [];
  const browserMenus = {
    removeAll(...args) {
      assert.equal(args.length, 0, "browser.* removeAll must be called with 0 arguments");
      events.push("removeAll");
      return Promise.resolve();
    },
    create(def, ...rest) {
      assert.equal(rest.length, 0, "browser.* create must be called with 1 argument");
      events.push(`create:${def.id}`);
      return Promise.resolve();
    },
  };

  const prevBrowser = globalThis.browser;
  globalThis.browser = { contextMenus: browserMenus };
  try {
    await removeAllContextMenus(browserMenus, {});
    await createContextMenuItem({ id: "suzaku-save-video", title: "Save Video" }, browserMenus, {});
  } finally {
    if (prevBrowser === undefined) {
      delete globalThis.browser;
    } else {
      globalThis.browser = prevBrowser;
    }
  }

  assert.deepEqual(events, ["removeAll", "create:suzaku-save-video"]);
});
