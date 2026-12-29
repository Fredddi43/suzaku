import assert from "node:assert/strict";
import test from "node:test";

test("performBatchSave registers AbortController before loadSettings (early cancel) and interrupts slow in-flight tab fetch (M4, L4)", async (t) => {
  const originalBrowser = globalThis.browser;
  const originalFetch = globalThis.fetch;
  t.after(() => {
    globalThis.fetch = originalFetch;
    if (originalBrowser === undefined) delete globalThis.browser;
    else globalThis.browser = originalBrowser;
  });

  let messageListener;
  let releaseStorageGet;
  let tabFetchStarted;
  let tabFetchHang;
  let delayStorage = true;

  globalThis.browser = {
    runtime: {
      onInstalled: { addListener() {} },
      onMessage: { addListener(fn) { messageListener = fn; } },
      sendMessage() { return Promise.resolve(); },
      getURL: () => "moz-extension://test/",
    },
    storage: {
      local: {
        get() {
          if (delayStorage) {
            delayStorage = false;
            return new Promise((resolve) => {
              releaseStorageGet = () =>
                resolve({
                  connectionMode: "local",
                  downloadViaBrowser: true,
                  token: "",
                });
            });
          }
          return Promise.resolve({
            connectionMode: "local",
            downloadViaBrowser: true,
            token: "",
          });
        },
        set() { return Promise.resolve(); },
      },
      onChanged: { addListener() {} },
    },
    tabs: {
      sendMessage(_tabId, msg) {
        if (msg.type === "suzaku:fetch-media-data-url") {
          tabFetchStarted?.();
          return new Promise((resolve) => {
            tabFetchHang = resolve;
          });
        }
        return Promise.resolve({ ok: true });
      },
    },
  };

  globalThis.fetch = async (url) => {
    if (String(url).endsWith("/health")) {
      return Response.json({ ok: true, version: "0.1.3" });
    }
    return Response.json({ status: "success", data: [] });
  };

  await import("../background.js");
  const send = (msg, sender = {}) =>
    new Promise((resolve) => messageListener(msg, sender, resolve));

  // 1. Early cancel BEFORE loadSettings resolves.
  const earlyBatch = send({
    type: "suzaku:batch-save",
    tabId: 7,
    payload: {
      batchId: "early-1",
      items: [{ url: "https://example.org/a.png", kind: "image" }],
    },
  });
  const earlyCancel = await send({ type: "suzaku:cancel-batch-save", batchId: "early-1" });
  assert.equal(earlyCancel.cancelled, 1, "early cancel must find registered AbortController");
  releaseStorageGet();
  const earlyResult = await earlyBatch;
  assert.equal(earlyResult.ok, false);
  assert.equal(earlyResult.code, "ABORTED");
  assert.equal(earlyResult.outcome.total, 1);
  assert.equal(earlyResult.outcome.succeeded, 0);

  // 2. In-flight cancel while fetchMediaViaTab is hanging must abort immediately.
  delayStorage = false;
  const started = new Promise((r) => { tabFetchStarted = r; });
  const inflightBatch = send({
    type: "suzaku:batch-save",
    tabId: 7,
    payload: {
      batchId: "inflight-2",
      items: [{ url: "https://example.org/slow.png", kind: "image" }],
    },
  });
  await started;
  const cancelRes = await send({ type: "suzaku:cancel-batch-save", batchId: "inflight-2" });
  assert.equal(cancelRes.cancelled, 1);
  const inflightResult = await Promise.race([
    inflightBatch,
    new Promise((_, reject) =>
      setTimeout(() => reject(new Error("cancel waited on hanging tab fetch")), 500),
    ),
  ]);
  assert.equal(inflightResult.ok, false);
  assert.equal(inflightResult.code, "ABORTED");
  assert.equal(inflightResult.outcome.total, 1);
  tabFetchHang?.({ ok: false });
});
