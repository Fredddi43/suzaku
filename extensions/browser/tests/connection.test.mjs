import assert from "node:assert/strict";
import test from "node:test";

test("the worker connects with browser fetch and reuses the library directory", async (t) => {
  const originalFetch = globalThis.fetch;
  const originalChrome = globalThis.chrome;
  t.after(() => {
    globalThis.fetch = originalFetch;
    if (originalChrome === undefined) delete globalThis.chrome;
    else globalThis.chrome = originalChrome;
  });

  let listener;
  const removed = [];
  let storedSettings = {};
  let originPermissionGranted = true;
  globalThis.chrome = {
    runtime: {
      getURL: () => "chrome-extension://clipper/",
      onInstalled: { addListener() {} },
      onMessage: { addListener(fn) { listener = fn; } },
    },
    permissions: {
      async getAll() {
        return { origins: ["http://127.0.0.1/*", "https://*/*", "http://localhost/*", "http://nas/*"] };
      },
      async contains() {
        return originPermissionGranted;
      },
      async remove({ origins }) { removed.push(origins); return true; },
    },
    storage: { local: { async get() { return storedSettings; }, async set() {} } },
  };
  const calls = [];
  const directory = { name: "Studio", totalItems: 72, folders: [{ id: "1", name: "Inbox" }] };
  let denied = false;
  globalThis.fetch = async function (url, init) {
    if (this !== globalThis) throw new TypeError("Illegal invocation");
    assert.deepEqual(removed, [["http://127.0.0.1/*", "http://localhost/*"]]);
    const { origin, pathname } = new URL(url);
    assert.equal(origin, "http://127.0.0.1:47120");
    assert.equal(init.headers.Authorization, undefined);
    calls.push(pathname);
    if (pathname === "/health") return Response.json({ ok: true });
    if (denied) return Response.json({ error: "Access denied" }, { status: 401 });
    if (pathname === "/api/library/info") return Response.json({ status: "success", data: directory });
    if (pathname === "/api/folder/list") return Response.json({ status: "success", data: [] });
    throw new Error("Unexpected request");
  };
  await import("../background.js");
  const check = () => new Promise(resolve => listener({ type: "suzaku:check-connection" }, {}, resolve));
  const reply = await check();
  assert.equal(reply.ok, true);
  assert.equal(reply.libraryInfo.name, "Studio");
  assert.equal(reply.folders[0].name, "Inbox");
  assert.deepEqual(calls.splice(0), ["/health", "/api/library/info"]);

  directory.folders = [];
  assert.deepEqual((await check()).folders, []);
  assert.deepEqual(calls.splice(0), ["/health", "/api/library/info"]);

  delete directory.folders;
  assert.deepEqual((await check()).folders, []);
  assert.deepEqual(calls.splice(0), ["/health", "/api/library/info", "/api/folder/list"]);

  denied = true;
  const failed = await check();
  assert.equal(failed.ok, false);
  assert.equal(failed.code, "AUTH_REQUIRED");
  assert.deepEqual(failed.params, { reason: "invalid" });

  // Remote mode: missing host permission returns structured PERMISSION_REQUIRED with origin param.
  storedSettings = {
    connectionMode: "remote",
    serverUrl: "https://studio.example.ts.net:8443",
    token: "",
  };
  originPermissionGranted = false;
  const permDenied = await check();
  assert.equal(permDenied.ok, false);
  assert.equal(permDenied.code, "PERMISSION_REQUIRED");
  assert.deepEqual(permDenied.params, { origin: "https://studio.example.ts.net/*" });

  // Remote mode: missing access code returns structured AUTH_REQUIRED without bearer token jargon.
  originPermissionGranted = true;
  const missingCode = await check();
  assert.equal(missingCode.ok, false);
  assert.equal(missingCode.code, "AUTH_REQUIRED");
  assert.deepEqual(missingCode.params, { reason: "missing" });
  assert.equal(/bearer[\s-]*token/i.test(missingCode.error), false);
});
