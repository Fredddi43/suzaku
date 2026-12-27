import assert from "node:assert/strict";
import test from "node:test";

import { PhoenixClient } from "../src/ui/api.ts";
import {
  CHECK_HASHES_BATCH_SIZE,
  DEFAULT_CAMERA_BACKUP_CONFIG,
  loadBackupLedger,
  loadCameraBackupConfig,
  normalizeBackupTags,
  reconcileBackupLedger,
  runCameraBackupPass,
  saveCameraBackupConfig,
} from "../src/ui/cameraBackup.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";

function memoryKv() {
  const map = new Map();
  return {
    getString(key) {
      return map.get(key);
    },
    set(key, value) {
      map.set(key, value);
    },
    remove(key) {
      map.delete(key);
    },
  };
}

const makeHash = (n) => n.toString(16).padStart(64, "0");

const makeAsset = (i, albumId = "album-camera") => ({
  id: `image:${i}`,
  albumId,
  filename: `IMG_${String(i).padStart(4, "0")}.jpg`,
  mimeType: "image/jpeg",
  sizeBytes: 1024 * (i + 1),
  modifiedAtMs: 1_700_000_000_000 + i * 1000,
  isVideo: false,
});

const makeStaged = (asset, hash) => ({
  filename: asset.filename,
  mimeType: asset.mimeType,
  sizeBytes: asset.sizeBytes,
  transferPath: `uploads/00000000-0000-4000-8000-${String(asset.id.split(":")[1]).padStart(12, "0")}.transfer`,
  blake3: hash,
  base64Data: "",
});

test("camera backup is opt-in by default and requires albums + permission", async () => {
  const kv = memoryKv();
  const server = "http://desktop.local:47120";
  assert.deepEqual(loadCameraBackupConfig(server, kv), DEFAULT_CAMERA_BACKUP_CONFIG);

  let listed = 0;
  const deps = {
    kv,
    listAssets: async () => {
      listed += 1;
      return [makeAsset(1)];
    },
    hashAsset: async () => makeHash(1),
    stageAsset: async () => makeStaged(makeAsset(1), makeHash(1)),
    checkHashes: async () => new Set(),
    enqueueUpload: async () => ({ status: "uploaded", key: 1 }),
  };

  // Disabled by default
  const r1 = await runCameraBackupPass(server, DEFAULT_CAMERA_BACKUP_CONFIG, "authorized", false, deps);
  assert.equal(r1.scanned, 0);
  assert.equal(listed, 0);

  // Enabled without selected albums
  const noAlbums = saveCameraBackupConfig(server, { ...DEFAULT_CAMERA_BACKUP_CONFIG, enabled: true }, false, kv);
  const r2 = await runCameraBackupPass(server, noAlbums, "authorized", false, deps);
  assert.equal(r2.scanned, 0);
  assert.equal(listed, 0);

  // Enabled with album but denied permission
  const withAlbum = saveCameraBackupConfig(server, { ...noAlbums, albumIds: ["album-camera"] }, false, kv);
  const r3 = await runCameraBackupPass(server, withAlbum, "denied", false, deps);
  assert.equal(r3.scanned, 0);
  assert.equal(listed, 0);

  // Limited permission still backs up permitted assets
  const r4 = await runCameraBackupPass(server, withAlbum, "limited", false, deps);
  assert.equal(r4.scanned, 1);
  assert.equal(r4.queued, 1);
  assert.equal(r4.summary.backedUp, 1);
});

test("batch BLAKE3 pre-upload check skips duplicates in 256-hash batches and caches verified assets", async () => {
  const kv = memoryKv();
  const server = "http://desktop.local:47120";
  const config = saveCameraBackupConfig(
    server,
    {
      enabled: true,
      albumIds: ["album-camera"],
      chargingOnly: false,
      folderId: "folder-photos",
      tags: ["camera-backup", "phone"],
    },
    false,
    kv,
  );

  // 260 assets: forces two check-hashes batches (256 + 4). First 258 already exist on server.
  const assets = Array.from({ length: 260 }, (_, i) => makeAsset(i + 1));
  const existingOnServer = new Set(Array.from({ length: 258 }, (_, i) => makeHash(i + 1)));
  const batchSizes = [];
  let hashCalls = 0;
  let stageCalls = 0;
  const uploadedPayloads = [];

  const deps = {
    kv,
    listAssets: async () => assets,
    hashAsset: async (assetId) => {
      hashCalls += 1;
      return makeHash(Number(assetId.split(":")[1]));
    },
    stageAsset: async (assetId) => {
      stageCalls += 1;
      const idx = Number(assetId.split(":")[1]);
      return makeStaged(assets[idx - 1], makeHash(idx));
    },
    checkHashes: async (hashes) => {
      batchSizes.push(hashes.length);
      return new Set(hashes.filter((h) => existingOnServer.has(h)));
    },
    enqueueUpload: async (upload) => {
      uploadedPayloads.push(upload);
      return { status: "uploaded", key: uploadedPayloads.length };
    },
  };

  const pass1 = await runCameraBackupPass(server, config, "authorized", false, deps);
  assert.deepEqual(batchSizes, [CHECK_HASHES_BATCH_SIZE, 4]);
  assert.equal(pass1.skipped, 258);
  assert.equal(pass1.queued, 2);
  assert.equal(stageCalls, 2, "must not stage already-existing files");
  assert.equal(uploadedPayloads.length, 2);
  assert.equal(uploadedPayloads[0].folderId, "folder-photos");
  assert.deepEqual(uploadedPayloads[0].tags, ["camera-backup", "phone"]);
  assert.equal(uploadedPayloads[0].dataBase64, "", "must stream from disk, never base64");
  assert.equal(pass1.summary.skipped, 258);
  assert.equal(pass1.summary.backedUp, 2);

  // Re-scanning the same album must not re-hash or re-check already-verified assets.
  hashCalls = 0;
  batchSizes.length = 0;
  const pass2 = await runCameraBackupPass(server, config, "authorized", false, deps);
  assert.equal(hashCalls, 0);
  assert.deepEqual(batchSizes, []);
  assert.equal(pass2.summary.skipped, 258);
  assert.equal(pass2.summary.backedUp, 2);
});

test("falls back cleanly to upload-time deduplication when server lacks POST /api/item/check-hashes", async () => {
  const kv = memoryKv();
  const server = "http://old-phoenixd.local:47120";
  const config = saveCameraBackupConfig(
    server,
    { enabled: true, albumIds: ["album-camera"], chargingOnly: false, folderId: null, tags: [] },
    false,
    kv,
  );
  const assets = [makeAsset(1), makeAsset(2)];
  const enqueued = [];

  const result = await runCameraBackupPass(server, config, "authorized", false, {
    kv,
    listAssets: async () => assets,
    hashAsset: async (id) => makeHash(Number(id.split(":")[1])),
    stageAsset: async (id) => makeStaged(assets[Number(id.split(":")[1]) - 1], makeHash(Number(id.split(":")[1]))),
    checkHashes: async () => null, // simulates HTTP 404/405 from older phoenixd
    enqueueUpload: async (upload) => {
      enqueued.push(upload.filename);
      return { status: "uploaded", key: enqueued.length };
    },
  });

  assert.equal(result.usedFallbackDedup, true);
  assert.equal(result.queued, 2);
  assert.deepEqual(enqueued, ["IMG_0001.jpg", "IMG_0002.jpg"]);
});

test("Wi-Fi-only and charging-only gates pause and resume cleanly", async () => {
  const kv = memoryKv();
  const server = "http://desktop.local:47120";
  const config = saveCameraBackupConfig(
    server,
    { enabled: true, albumIds: ["album-camera"], chargingOnly: true, folderId: null, tags: [] },
    true,
    kv,
  );
  let waitingWifi = true;
  let waitingCharge = true;
  const uploaded = [];

  const deps = {
    kv,
    listAssets: async () => [makeAsset(1)],
    hashAsset: async () => makeHash(1),
    stageAsset: async () => makeStaged(makeAsset(1), makeHash(1)),
    checkHashes: async () => new Set(),
    enqueueUpload: async (u) => {
      uploaded.push(u);
      return { status: "queued", key: 42 };
    },
    isWaitingForWifi: () => waitingWifi,
    isWaitingForCharging: () => waitingCharge,
  };

  // Paused on cellular when Wi-Fi-only is on
  const pausedWifi = await runCameraBackupPass(server, config, "authorized", true, deps);
  assert.equal(pausedWifi.pausedReason, "wifi");
  assert.equal(uploaded.length, 0);

  // Back on Wi-Fi, still unplugged -> paused for charging
  waitingWifi = false;
  const pausedCharge = await runCameraBackupPass(server, config, "authorized", true, deps);
  assert.equal(pausedCharge.pausedReason, "charging");
  assert.equal(uploaded.length, 0);

  // Plugged in -> resumes cleanly
  waitingCharge = false;
  const resumed = await runCameraBackupPass(server, config, "authorized", true, deps);
  assert.equal(resumed.pausedReason, null);
  assert.equal(resumed.queued, 1);
  assert.equal(uploaded[0].requiresCharging, true);
  assert.equal(resumed.summary.pending, 1);

  // Reconcile once upload completes in OfflineIndex
  const reconciled = reconcileBackupLedger(server, (key) => (key === 42 ? { status: "uploaded" } : { status: "queued" }), kv);
  assert.equal(reconciled.changed, true);
  assert.equal(reconciled.summary.backedUp, 1);
  assert.equal(reconciled.summary.pending, 0);
  assert.equal(loadBackupLedger(server, kv)["image:1"].status, "backed_up");
});

test("OfflineLibrary pauses charging-gated uploads when unplugged and resumes when charging", async () => {
  let onBattery = true;
  setNativeModuleForTests({
    waitingForWifi: () => false,
    waitingForCharging: () => onBattery,
    setWifiOnly: () => {},
    setChargingOnly: () => {},
  });

  try {
    const kv = memoryKv();
    const index = new OfflineLibrary("http://desktop.local:47120", kv, {
      writeCacheFile: async () => true,
      readCacheFile: async () => "AAAA",
      deleteCacheFile: async () => true,
      nativeAvailable: () => false,
    });
    const transferPath = "uploads/11111111-1111-4111-8111-111111111111.transfer";
    await index.enqueueUpload({
      filename: "IMG_9999.jpg",
      mimeType: "image/jpeg",
      dataBase64: "",
      transferPath,
      sizeBytes: 1024,
      requiresCharging: true,
    });

    let uploadsAttempted = 0;
    const client = {
      updateItem: async () => null,
      uploadItem: async () => {
        uploadsAttempted += 1;
        return {
          id: "item-9999",
          name: "IMG_9999",
          ext: "jpg",
          kind: "image",
          size: 1024,
          width: 100,
          height: 100,
          star: 0,
          tags: [],
          folders: [],
          url: "",
          annotation: "",
          palettes: [],
          modifiedAt: Date.now(),
        };
      },
    };

    // Unplugged: upload stays queued
    await index.flush(client);
    assert.equal(uploadsAttempted, 0);
    assert.equal(index.queue.length, 1);

    // Plugged in: upload resumes and completes
    onBattery = false;
    await index.flush(client);
    assert.equal(uploadsAttempted, 1);
    assert.equal(index.queue.length, 0);
  } finally {
    setNativeModuleForTests(undefined);
  }
});

test("PhoenixClient.checkHashes handles 200 and 404 fallback, and uploadItem routes folderId + tags", async () => {
  const originalFetch = globalThis.fetch;
  const calls = [];
  globalThis.fetch = async (url, init = {}) => {
    const href = String(url);
    calls.push({ href, method: init.method ?? "GET", body: init.body });
    if (href.endsWith("/api/item/check-hashes")) {
      const parsed = JSON.parse(String(init.body));
      if (parsed.hashes.includes(makeHash(99))) {
        return new Response(JSON.stringify({ status: "error", message: "Not Found" }), { status: 404 });
      }
      return new Response(JSON.stringify({ status: "success", data: { existing: [makeHash(1)] } }), { status: 200 });
    }
    if (href.endsWith("/api/item/update")) {
      return new Response(
        JSON.stringify({
          status: "success",
          data: { id: "i1", name: "IMG_0001", ext: "jpg", size: 100, width: 10, height: 10, tags: ["camera-backup", "phone"], folders: ["f1"] },
        }),
        { status: 200 },
      );
    }
    return new Response("{}", { status: 200 });
  };

  let uploadedUrl = "";
  setNativeModuleForTests({
    uploadFile: async (url) => {
      uploadedUrl = url;
      return JSON.stringify({
        status: 200,
        body: JSON.stringify({
          status: "success",
          data: { id: "i1", name: "IMG_0001", ext: "jpg", size: 100, width: 10, height: 10, tags: [], folders: ["f1"] },
        }),
      });
    },
  });

  try {
    const client = new PhoenixClient("http://desktop.local:47120", "tok");
    const matched = await client.checkHashes([makeHash(1), makeHash(2)]);
    assert.deepEqual([...matched], [makeHash(1)]);

    // 404 from older phoenixd returns null
    const fallback = await client.checkHashes([makeHash(99)]);
    assert.equal(fallback, null);

    // Stream upload passes folderId and tags, and falls back to updateItem addTags when server didn't attach them
    const item = await client.uploadItem({
      filename: "IMG_0001.jpg",
      mimeType: "image/jpeg",
      folderId: "f1",
      tags: normalizeBackupTags("camera-backup, phone, camera-backup"),
      dataBase64: "",
      transferPath: "uploads/22222222-2222-4222-8222-222222222222.transfer",
    });
    assert.ok(uploadedUrl.includes("folderId=f1"));
    assert.ok(uploadedUrl.includes("tags=camera-backup%2Cphone"));
    assert.deepEqual(item.tags, ["camera-backup", "phone"]);
    assert.ok(calls.some((c) => c.href.endsWith("/api/item/update")));
  } finally {
    globalThis.fetch = originalFetch;
    setNativeModuleForTests(undefined);
  }
});
