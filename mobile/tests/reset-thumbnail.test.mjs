import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import {
  PhoenixClient,
  SuzakuApiError,
  invalidateResetThumbnail,
  isRecentThumbnail,
  mediaPath,
  pdfPageMediaPath,
  resetThumbnailAvailability,
  touchThumbnail,
} from "../src/ui/api.ts";
import {
  READ_ONLY_MESSAGE,
  READ_ONLY_STATUS,
  runReadOnlyGuardedWrite,
} from "../src/ui/readOnly.ts";

function makeMemoryKv() {
  const map = new Map();
  return {
    getString: (key) => map.get(key),
    set: (key, value) => map.set(key, value),
    remove: (key) => map.delete(key),
  };
}

test("PhoenixClient.resetThumbnail posts /api/item/resetThumbnail with auth & device headers and handles 200/401/403/422/423", async () => {
  const calls = [];
  const origFetch = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    calls.push({
      url: String(url),
      method: init?.method,
      headers: init?.headers,
      body: init?.body,
    });
    const parsed = init?.body ? JSON.parse(String(init.body)) : {};
    if (parsed.id === "READONLY") {
      return {
        ok: false,
        status: 423,
        headers: { get: () => "application/json" },
        json: async () => ({ error: "Read-Only Mode is on in Suzaku Desktop" }),
      };
    }
    if (parsed.id === "LOCKED01") {
      return {
        ok: false,
        status: 403,
        headers: { get: () => "application/json" },
        json: async () => ({ error: "folder is locked" }),
      };
    }
    if (parsed.id === "UNAUTH01") {
      return {
        ok: false,
        status: 401,
        headers: { get: () => "application/json" },
        json: async () => ({ error: "missing or invalid bearer token" }),
      };
    }
    if (parsed.id === "BROKEN01") {
      return {
        ok: false,
        status: 422,
        headers: { get: () => "application/json" },
        json: async () => ({ error: "could not regenerate default video cover from original" }),
      };
    }
    if (parsed.id === "ZIP00001") {
      return {
        ok: true,
        status: 200,
        headers: { get: () => "application/json" },
        json: async () => ({
          status: "success",
          data: {
            id: "ZIP00001",
            palettes: [],
            width: 0,
            height: 0,
            customThumbnailRemoved: true,
            thumbnailRegenerated: false,
            thumbnailPath: null,
            modifiedAtMs: 1_770_000_000_123,
          },
        }),
      };
    }
    return {
      ok: true,
      status: 200,
      headers: { get: () => "application/json" },
      json: async () => ({
        status: "success",
        data: {
          id: parsed.id,
          palettes: ["#143ce6", "#2050d0"],
          width: 1920,
          height: 1080,
          customThumbnailRemoved: true,
          thumbnailRegenerated: true,
          thumbnailPath: "/data/uploads/VID001.info/clip_thumbnail.jpg",
          modifiedAtMs: 1_770_000_000_999,
        },
      }),
    };
  };

  try {
    const client = new PhoenixClient("http://127.0.0.1:41595", "mobile-token");

    await assert.rejects(() => client.resetThumbnail("   "), /Missing item id/);
    assert.equal(calls.length, 0);

    const videoReset = await client.resetThumbnail("VID001");
    assert.equal(videoReset.id, "VID001");
    assert.deepEqual(videoReset.palettes, ["#143ce6", "#2050d0"]);
    assert.equal(videoReset.width, 1920);
    assert.equal(videoReset.height, 1080);
    assert.equal(videoReset.customThumbnailRemoved, true);
    assert.equal(videoReset.thumbnailRegenerated, true);
    assert.equal(videoReset.thumbnailPath, "/data/uploads/VID001.info/clip_thumbnail.jpg");
    assert.equal(videoReset.modifiedAtMs, 1_770_000_000_999);
    assert.equal(calls[0].url, "http://127.0.0.1:41595/api/item/resetThumbnail");
    assert.equal(calls[0].method, "POST");
    assert.equal(calls[0].headers["Authorization"], "Bearer mobile-token");
    assert.equal(calls[0].headers["Content-Type"], "application/json");
    assert.ok(calls[0].headers["X-Suzaku-Device-Id"], "device id header sent");
    assert.ok(calls[0].headers["X-Suzaku-Device-Name"], "device name header sent");
    assert.deepEqual(JSON.parse(calls[0].body), { id: "VID001" });

    const zipReset = await client.resetThumbnail("ZIP00001");
    assert.equal(zipReset.customThumbnailRemoved, true);
    assert.equal(zipReset.thumbnailRegenerated, false);
    assert.equal(zipReset.thumbnailPath, null);
    assert.deepEqual(zipReset.palettes, []);

    await assert.rejects(
      () => client.resetThumbnail("READONLY"),
      (err) => err instanceof SuzakuApiError && err.status === READ_ONLY_STATUS,
    );
    await assert.rejects(
      () => client.resetThumbnail("LOCKED01"),
      (err) => err instanceof SuzakuApiError && err.status === 403,
    );
    await assert.rejects(
      () => client.resetThumbnail("UNAUTH01"),
      (err) => err instanceof SuzakuApiError && err.status === 401,
    );
    await assert.rejects(
      () => client.resetThumbnail("BROKEN01"),
      (err) => err instanceof SuzakuApiError && err.status === 422,
    );
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("invalidateResetThumbnail purges primary + PDF page caches, bumps revision, and refreshes", async () => {
  const server = "http://127.0.0.1:41595";
  const kv = makeMemoryKv();
  const deleted = [];
  const files = {
    hasCacheFile: async () => false,
    deleteCacheFile: async (p) => {
      deleted.push(p);
    },
  };

  const primary = mediaPath(server, "doc-1", "thumbnail");
  const pdfPage1 = pdfPageMediaPath(server, "doc-1", 1);
  const pdfPage2 = pdfPageMediaPath(server, "doc-1", 2);
  const untouched = mediaPath(server, "other-2", "thumbnail");

  await touchThumbnail(primary, kv, files);
  await touchThumbnail(pdfPage1, kv, files);
  await touchThumbnail(pdfPage2, kv, files);
  await touchThumbnail(untouched, kv, files);

  assert.equal(isRecentThumbnail(primary, kv), true);
  assert.equal(isRecentThumbnail(pdfPage1, kv), true);
  assert.equal(isRecentThumbnail(pdfPage2, kv), true);
  assert.equal(isRecentThumbnail(untouched, kv), true);

  let revisionBumps = 0;
  let refreshes = 0;
  await invalidateResetThumbnail(server, "mobile-token", "doc-1", {
    kv,
    files,
    bumpRevision: () => {
      revisionBumps += 1;
    },
    refresh: async () => {
      refreshes += 1;
    },
  });

  assert.equal(revisionBumps, 1);
  assert.equal(refreshes, 1);
  assert.ok(deleted.includes(primary), "primary thumbnail deleted");
  assert.ok(deleted.includes(pdfPage1), "PDF page 1 thumbnail deleted");
  assert.ok(deleted.includes(pdfPage2), "PDF page 2 thumbnail deleted");
  assert.equal(deleted.includes(untouched), false, "unrelated item thumbnail preserved");
  assert.equal(isRecentThumbnail(primary, kv), false);
  assert.equal(isRecentThumbnail(pdfPage1, kv), false);
  assert.equal(isRecentThumbnail(pdfPage2, kv), false);
  assert.equal(isRecentThumbnail(untouched, kv), true);
});

test("resetThumbnail respects Read-Only Mode guard and latches on 423", async () => {
  let latched = false;
  const guard = {
    isReadOnly: () => latched,
    latchReadOnly: () => {
      latched = true;
    },
  };

  let calls = 0;
  await assert.rejects(
    runReadOnlyGuardedWrite(guard, async () => {
      calls += 1;
      throw new SuzakuApiError("Read-Only Mode is on", READ_ONLY_STATUS);
    }),
    (err) => err instanceof Error && err.message === READ_ONLY_MESSAGE,
  );
  assert.equal(calls, 1);
  assert.equal(latched, true);

  // Subsequent attempt is refused upfront before calling the server.
  await assert.rejects(
    runReadOnlyGuardedWrite(guard, async () => {
      calls += 1;
      return null;
    }),
    (err) => err instanceof Error && err.message === READ_ONLY_MESSAGE,
  );
  assert.equal(calls, 1);
});

test("resetThumbnailAvailability hides in demo/trash and disables offline or read-only", () => {
  assert.deepEqual(
    resetThumbnailAvailability({ demoMode: true, online: true, readOnlyMode: false, trashed: false }),
    { visible: false, enabled: false, reason: "demo" },
  );
  assert.deepEqual(
    resetThumbnailAvailability({ demoMode: false, online: true, readOnlyMode: false, trashed: true }),
    { visible: false, enabled: false, reason: "trashed" },
  );
  assert.deepEqual(
    resetThumbnailAvailability({ demoMode: false, online: false, readOnlyMode: false, trashed: false }),
    { visible: true, enabled: false, reason: "offline" },
  );
  assert.deepEqual(
    resetThumbnailAvailability({ demoMode: false, online: true, readOnlyMode: true, trashed: false }),
    { visible: true, enabled: false, reason: "readOnly" },
  );
  assert.deepEqual(
    resetThumbnailAvailability({ demoMode: false, online: true, readOnlyMode: false, trashed: false }),
    { visible: true, enabled: true, reason: "ready" },
  );
});

test("store, ViewerScreen, and InfoScreen wire resetItemThumbnail cleanly", () => {
  const storeSrc = fs.readFileSync(new URL("../src/ui/store.tsx", import.meta.url), "utf8");
  const viewerSrc = fs.readFileSync(new URL("../src/ui/screens/ViewerScreen.tsx", import.meta.url), "utf8");
  const infoSrc = fs.readFileSync(new URL("../src/ui/screens/InfoScreen.tsx", import.meta.url), "utf8");

  assert.match(storeSrc, /resetItemThumbnail: async \(id\) => \{[\s\S]{0,600}runReadOnlyGuardedWrite\(/);
  assert.match(storeSrc, /s\.client\.resetThumbnail\(id\)/);
  assert.match(storeSrc, /invalidateResetThumbnail\(s\.client\.baseUrl, s\.client\.token, id/);

  assert.match(viewerSrc, /resetThumbnailAvailability\(/);
  assert.match(viewerSrc, /store\.resetItemThumbnail\?\.\(item\.id\)/);
  assert.match(viewerSrc, /t\("viewerui\.restore_original_cover"\)/);
  assert.match(viewerSrc, /"viewerui\.reset_thumbnail"/);

  assert.match(infoSrc, /resetThumbnailAvailability\(/);
  assert.match(infoSrc, /store\.resetItemThumbnail\?\.\(item\.id\)/);
  assert.match(infoSrc, /icon="restore"/);
});
