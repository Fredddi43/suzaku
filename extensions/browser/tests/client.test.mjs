import assert from "node:assert/strict";
import test from "node:test";

import {
  SuzakuApiError,
  SuzakuClient,
  detectLocalServer,
  resolveClientForSettings,
} from "../lib/client.js";

function jsonResponse(body, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

test("SuzakuClient sends bearer token only in Authorization header and never in URLs", async () => {
  const calls = [];
  const token = "top-secret-token-12345";
  const client = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120/",
    token,
    fetchImpl: async (url, init) => {
      calls.push({ url, init });
      if (url.endsWith("/health")) {
        return jsonResponse({ ok: true, service: "suzakud", version: "0.1.0", epoch: 1 });
      }
      if (url.endsWith("/api/library/info")) {
        return jsonResponse({ status: "success", data: { name: "Studio", totalItems: 42 } });
      }
      if (url.endsWith("/api/folder/list")) {
        return jsonResponse({ status: "success", data: [{ id: "1", name: "Inbox", parent: null }] });
      }
      throw new Error(`Unexpected URL: ${url}`);
    },
  });

  const health = await client.checkHealth();
  assert.equal(health.ok, true);
  const info = await client.getLibraryInfo();
  assert.equal(info.name, "Studio");
  const folders = await client.listFolders();
  assert.equal(folders.length, 1);

  assert.equal(calls.length, 3);
  for (const call of calls) {
    assert.equal(call.url.includes(token), false, "token must never appear in request URL");
    assert.equal(call.init.credentials, "omit");
  }
  assert.equal(calls[0].init.headers.Authorization, undefined);
  assert.equal(calls[1].init.headers.Authorization, `Bearer ${token}`);
  assert.equal(calls[2].init.headers.Authorization, `Bearer ${token}`);
});

test("SuzakuClient supports tokenless loopback mode but refuses tokenless remote servers", async () => {
  const seenHeaders = [];
  const localClient = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "",
    allowTokenless: true,
    fetchImpl: async (url, init) => {
      seenHeaders.push({ url, headers: init.headers, body: init.body ? JSON.parse(init.body) : null });
      if (url.endsWith("/api/folder/create")) {
        return jsonResponse({ status: "success", data: { id: "fld-new", name: "Shots" } });
      }
      if (url.endsWith("/api/item/addFromURL")) {
        return jsonResponse({ status: "success", data: { id: "item-1" } });
      }
      if (url.endsWith("/api/item/addBookmark")) {
        return jsonResponse({ status: "success", data: { id: "bm-1" } });
      }
      throw new Error(`Unexpected URL: ${url}`);
    },
  });

  const folder = await localClient.createFolder({ folderName: "Shots", parent: "fld-root" });
  assert.equal(folder.id, "fld-new");
  const savedImg = await localClient.addFromUrl({
    url: "data:image/png;base64,iVBORw0KGgo=",
    name: "Retina Shot",
    website: "https://example.com",
    folderId: "fld-new",
    star: 4,
    annotation: "Hero section",
  });
  assert.equal(savedImg.id, "item-1");
  const savedBm = await localClient.addBookmark({
    url: "https://example.com/guide",
    name: "Guide",
    folderId: "fld-new",
  });
  assert.equal(savedBm.id, "bm-1");

  assert.equal(seenHeaders.length, 3);
  for (const call of seenHeaders) {
    assert.equal(call.headers.Authorization, undefined, "tokenless loopback omits Authorization");
  }
  assert.deepEqual(seenHeaders[0].body, { folderName: "Shots", parent: "fld-root" });
  assert.equal(seenHeaders[1].body.star, 4);
  assert.equal(seenHeaders[1].body.annotation, "Hero section");

  // Even if `allowTokenless: true` is passed for a non-loopback URL, client MUST require a token.
  const remoteNoToken = new SuzakuClient({
    serverUrl: "http://192.168.1.5:47120",
    token: "",
    allowTokenless: true,
    fetchImpl: async () => {
      throw new Error("must never send tokenless remote request");
    },
  });
  assert.equal(remoteNoToken.allowTokenless, false);
  await assert.rejects(
    () => remoteNoToken.getLibraryInfo(),
    (err) => err instanceof SuzakuApiError && err.status === 401 && err.code === "AUTH_REQUIRED",
  );
});

test("detectLocalServer probes 127.0.0.1 first and falls back to localhost", async () => {
  const attempted = [];
  const detected = await detectLocalServer({
    fetchImpl: async (url) => {
      attempted.push(url);
      if (url.startsWith("http://127.0.0.1:47120")) {
        throw new TypeError("ECONNREFUSED");
      }
      if (url === "http://localhost:47120/health") {
        return jsonResponse({ ok: true, service: "suzakud", version: "0.4.0", epoch: 7 });
      }
      throw new Error(`Unexpected URL: ${url}`);
    },
  });

  assert.deepEqual(attempted, [
    "http://127.0.0.1:47120/health",
    "http://localhost:47120/health",
  ]);
  assert.equal(detected.serverUrl, "http://localhost:47120");
  assert.equal(detected.health.version, "0.4.0");
  assert.equal(detected.client.allowTokenless, true);

  await assert.rejects(
    () =>
      detectLocalServer({
        fetchImpl: async () => {
          throw new TypeError("Failed to fetch");
        },
      }),
    (err) => err instanceof SuzakuApiError && err.code === "LOCAL_OFFLINE",
  );
});

test("resolveClientForSettings honors local auto-detection and remote override", async () => {
  const localResolved = await resolveClientForSettings(
    { connectionMode: "local", serverUrl: "https://ignored.example", token: "ignored-token" },
    {
      fetchImpl: async (url) => {
        assert.equal(url, "http://127.0.0.1:47120/health");
        return jsonResponse({ ok: true, service: "suzakud", version: "0.4.0", epoch: 1 });
      },
    },
  );
  assert.equal(localResolved.mode, "local");
  assert.equal(localResolved.serverUrl, "http://127.0.0.1:47120");
  assert.equal(localResolved.client.token, "");
  assert.equal(localResolved.client.allowTokenless, true);

  const remoteResolved = await resolveClientForSettings(
    {
      connectionMode: "remote",
      serverUrl: "https://studio.ts.net/",
      token: "mobile-token-abc",
    },
    {
      fetchImpl: async (url) => {
        assert.equal(url, "https://studio.ts.net/health");
        return jsonResponse({ ok: true, service: "suzakud", version: "0.4.0", epoch: 2 });
      },
    },
  );
  assert.equal(remoteResolved.mode, "remote");
  assert.equal(remoteResolved.serverUrl, "https://studio.ts.net");
  assert.equal(remoteResolved.client.token, "mobile-token-abc");
  assert.equal(remoteResolved.client.allowTokenless, false);
});

test("SuzakuClient refuses authenticated routes when token is empty and classifies 401/403/network errors", async () => {
  const unconfigured = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "",
    fetchImpl: async () => {
      throw new Error("fetch should not be called without a token");
    },
  });

  await assert.rejects(
    () => unconfigured.addBookmark({ url: "https://example.com", name: "Example" }),
    (err) => err instanceof SuzakuApiError && err.status === 401 && err.code === "AUTH_REQUIRED",
  );

  const token = "bad-secret-token";
  const authFailClient = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token,
    fetchImpl: async () =>
      jsonResponse({ ok: false, error: `missing or invalid bearer token ${token}` }, 401),
  });

  await assert.rejects(
    () => authFailClient.getLibraryInfo(),
    (err) =>
      err instanceof SuzakuApiError &&
      err.status === 401 &&
      err.code === "AUTH_REQUIRED" &&
      !err.message.includes(token),
  );

  const offlineClient = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "valid-token",
    fetchImpl: async () => {
      throw new TypeError("Failed to fetch");
    },
  });

  await assert.rejects(
    () => offlineClient.checkHealth(),
    (err) => err instanceof SuzakuApiError && err.code === "NETWORK_ERROR" && err.status === 0,
  );
});

test("SuzakuClient.addFromUrls chunks >100 items and aggregates per-item results accurately", async () => {
  const chunkSizes = [];
  const client = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "valid-token",
    fetchImpl: async (url, init) => {
      assert.equal(url, "http://127.0.0.1:47120/api/item/addFromURLs");
      assert.equal(init.method, "POST");
      assert.equal(init.headers.Authorization, "Bearer valid-token");
      const parsed = JSON.parse(init.body);
      chunkSizes.push(parsed.items.length);
      assert.equal(parsed.folderId, "folder-9");
      assert.ok(parsed.items.length <= 100);

      const results = parsed.items.map((_, index) =>
        index === 2
          ? { index, status: "error", error: "unsupported media type" }
          : { index, status: "success", data: { id: `item-${chunkSizes.length}-${index}` } },
      );
      return jsonResponse({ status: "success", data: results });
    },
  });

  const items = Array.from({ length: 105 }, (_, i) => ({
    url: `https://cdn.example.com/pic-${i}.jpg`,
    website: "https://example.com/gallery",
  }));

  const progressEvents = [];
  const outcome = await client.addFromUrls(items, {
    folderId: "folder-9",
    onChunkProgress: (evt) => progressEvents.push(evt),
  });

  assert.deepEqual(chunkSizes, [100, 5]);
  assert.equal(outcome.total, 105);
  assert.equal(outcome.succeeded, 103);
  assert.equal(outcome.failed, 2);
  assert.equal(outcome.results[2].status, "error");
  assert.equal(outcome.results[2].index, 2);
  assert.equal(outcome.results[102].status, "error");
  assert.equal(outcome.results[102].index, 102);
  assert.equal(outcome.results[104].status, "success");
  assert.equal(outcome.results[104].index, 104);
  assert.equal(progressEvents.length, 2);
  assert.equal(progressEvents[1].completed, 105);
});

test("SuzakuClient.addFromUrls uploads chunks with bounded concurrency and handles partial chunk failures", async () => {
  let inFlight = 0;
  let peakInFlight = 0;
  let requestSeq = 0;
  const client = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "valid-token",
    fetchImpl: async (_url, init) => {
      const seq = requestSeq;
      requestSeq += 1;
      inFlight += 1;
      peakInFlight = Math.max(peakInFlight, inFlight);
      await new Promise((r) => setTimeout(r, 15));
      inFlight -= 1;

      const parsed = JSON.parse(init.body);
      if (seq === 2) {
        return jsonResponse({ status: "error", error: "Temporary server error" }, 500);
      }
      return jsonResponse({
        status: "success",
        data: parsed.items.map((it, idx) => ({
          index: idx,
          status: "success",
          data: { id: `saved-${it.url}` },
        })),
      });
    },
  });

  const items = Array.from({ length: 70 }, (_, i) => ({
    url: `https://cdn.example.com/item-${i}.jpg`,
  }));

  const progress = [];
  const outcome = await client.addFromUrls(items, {
    maxBatchSize: 10,
    maxConcurrency: 3,
    onChunkProgress: (evt) => progress.push(evt),
  });

  assert.equal(peakInFlight, 3, `expected bounded upload concurrency 3, got ${peakInFlight}`);
  assert.equal(outcome.total, 70);
  assert.equal(outcome.succeeded, 60);
  assert.equal(outcome.failed, 10);
  for (let i = 20; i < 30; i += 1) {
    assert.equal(outcome.results[i].status, "error");
    assert.match(outcome.results[i].error, /Temporary server error/);
  }
  assert.equal(outcome.results[0].status, "success");
  assert.equal(outcome.results[69].status, "success");
  assert.equal(progress.length, 7);
  assert.equal(progress[progress.length - 1].completed, 70);
});

test("SuzakuClient.addFromUrls aborts immediately on 401 auth failure", async () => {
  let seqCalls = 0;
  const seqClient = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "expired-token",
    fetchImpl: async () => {
      seqCalls += 1;
      return jsonResponse({ ok: false, error: "missing or invalid bearer token" }, 401);
    },
  });

  const items = Array.from({ length: 150 }, (_, i) => ({
    url: `https://cdn.example.com/pic-${i}.jpg`,
  }));

  await assert.rejects(
    () => seqClient.addFromUrls(items, { maxConcurrency: 1 }),
    (err) => err instanceof SuzakuApiError && err.status === 401,
  );
  assert.equal(seqCalls, 1, "must not send second chunk after 401");

  // Under concurrent uploads, queued chunks must never start and in-flight chunks receive abort signal.
  let concurrentCalls = 0;
  let abortedSignals = 0;
  const concClient = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "expired-token",
    fetchImpl: async (_url, init) => {
      const idx = concurrentCalls;
      concurrentCalls += 1;
      if (idx === 0) {
        return jsonResponse({ ok: false, error: "missing or invalid bearer token" }, 401);
      }
      return new Promise((_, reject) => {
        const onAbort = () => {
          abortedSignals += 1;
          const err = new Error("aborted");
          err.name = "AbortError";
          reject(err);
        };
        if (init.signal?.aborted) onAbort();
        else init.signal?.addEventListener("abort", onAbort, { once: true });
      });
    },
  });
  const manyItems = Array.from({ length: 500 }, (_, i) => ({
    url: `https://cdn.example.com/pic-${i}.jpg`,
  }));
  await assert.rejects(
    () => concClient.addFromUrls(manyItems, { maxConcurrency: 2 }),
    (err) => err instanceof SuzakuApiError && err.status === 401,
  );
  assert.ok(concurrentCalls <= 2, `must not dispatch queued chunks after 401 (got ${concurrentCalls})`);
  assert.equal(abortedSignals, concurrentCalls - 1);
});

test("SuzakuClient.addFromUrls aborts immediately on 423 read-only and network errors", async () => {
  const items = Array.from({ length: 150 }, (_, i) => ({
    url: `https://cdn.example.com/pic-${i}.jpg`,
  }));

  let readOnlyCalls = 0;
  const readOnlyClient = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "valid-token",
    fetchImpl: async () => {
      readOnlyCalls += 1;
      return jsonResponse({ status: "error", error: "Read-Only Mode is active" }, 423);
    },
  });
  await assert.rejects(
    () => readOnlyClient.addFromUrls(items, { maxConcurrency: 1 }),
    (err) => err instanceof SuzakuApiError && err.status === 423 && err.code === "READ_ONLY",
  );
  assert.equal(readOnlyCalls, 1, "must not send second chunk after 423");

  let netCalls = 0;
  const offlineClient = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "valid-token",
    fetchImpl: async () => {
      netCalls += 1;
      throw new TypeError("Failed to fetch");
    },
  });
  await assert.rejects(
    () => offlineClient.addFromUrls(items, { maxConcurrency: 1 }),
    (err) => err instanceof SuzakuApiError && err.status === 0 && err.code === "NETWORK_ERROR",
  );
  assert.equal(netCalls, 1, "must not send second chunk after network error");
});
