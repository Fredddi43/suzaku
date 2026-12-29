import assert from "node:assert/strict";
import test from "node:test";
import {
  activateCameraBackup,
  DEFAULT_CAMERA_BACKUP_CONFIG,
  disableCameraBackupOffline,
  forgetCameraBackup,
  loadCameraBackupConfig,
  normalizeBackupTags,
  readCameraBackupStatus,
  saveCameraBackupConfig,
  savedCameraBackupEnabled,
  startCameraBackupStatusMonitor,
  stopCameraBackup,
  syncCameraBackup,
} from "../src/ui/cameraBackup.ts";
import { openAppSettings, setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { normalizeLibraryInfo } from "../src/ui/protocol.ts";
import { storage, profileIdForOrigin } from "../src/ui/storage.ts";

const origin = "https://photos.test";
const other = "https://other.test";
const library = "a".repeat(64);
const token = "profile-fixture";
const enabled = {
  ...DEFAULT_CAMERA_BACKUP_CONFIG, enabled: true, albumIds: ["camera", "video"],
  wifiOnly: false, chargingOnly: true, folderId: "12", tags: ["phone"],
};

function bridge(t) {
  const calls = [];
  setNativeModuleForTests({
    configureCameraBackup(json, credential) {
      calls.push({ config: json ? JSON.parse(json) : null, credential });
      return true;
    },
  });
  t.after(() => {
    forgetCameraBackup(origin);
    forgetCameraBackup(other);
    storage.remove("cache/wifi");
    setNativeModuleForTests(undefined);
  });
  return calls;
}

test("requires a verified capable desktop, explicit consent and at least one selected album", t => {
  const calls = bridge(t);
  assert.equal(normalizeLibraryInfo({ backupLibraryId: "invalid" }).backupLibraryId, undefined);
  assert.equal(normalizeLibraryInfo({ backupLibraryId: library }).backupLibraryId, library);
  assert.equal(activateCameraBackup(origin, "", library), null);
  assert.equal(activateCameraBackup(origin, token, undefined), null);
  const dest = activateCameraBackup(origin, token, library);
  assert.equal(loadCameraBackupConfig(dest).enabled, false);
  assert.ok(saveCameraBackupConfig(dest, { ...enabled, albumIds: [] }));
  assert.ok(calls.every(call => !call.config && !call.credential));
  assert.ok(saveCameraBackupConfig(dest, enabled));
  const { config, credential } = calls.at(-1);
  assert.deepEqual(config, { ...enabled, ...dest, wifiOnly: false });
  assert.equal(config.profileId, profileIdForOrigin(origin));
  assert.equal(credential, token);
  assert.ok(!JSON.stringify(config).includes(token));
  assert.ok(!storage.getString("camera-backup/v2/" + encodeURIComponent(origin)).includes(token));
  assert.deepEqual(normalizeBackupTags("phone, Camera, PHONE, "), ["phone", "Camera"]);
});

test("switches without the settings screen, rejects stale permission callbacks and scopes by library", t => {
  const calls = bridge(t);
  const first = activateCameraBackup(origin, token, library);
  saveCameraBackupConfig(first, enabled);
  stopCameraBackup();
  assert.equal(calls.at(-1).config, null);
  const second = activateCameraBackup(other, "other-fixture", library);
  assert.equal(loadCameraBackupConfig(second).enabled, false);
  assert.equal(saveCameraBackupConfig(first, enabled), false);
  assert.equal(calls.at(-1).config, null);
  const back = activateCameraBackup(origin, token, library);
  assert.equal(calls.at(-1).config.scope, first.scope);
  assert.equal(saveCameraBackupConfig(first, enabled), false);
  assert.notEqual(first, back);
  const replaced = activateCameraBackup(origin, token, "b".repeat(64));
  assert.equal(calls.at(-1).config, null);
  assert.equal(loadCameraBackupConfig(replaced).enabled, false);
  assert.equal(saveCameraBackupConfig(back, enabled), false);
  assert.equal(calls.at(-1).config, null);
});

test("camera backup Wi-Fi policy seeds from legacy cache/wifi once and stays independent thereafter", t => {
  const calls = bridge(t);
  const dest = activateCameraBackup(origin, token, library);
  // Simulate a pre-migration config without an explicit wifiOnly field while global cache/wifi is "yes".
  storage.set("cache/wifi", "yes");
  const legacyKey = "camera-backup/v2/" + encodeURIComponent(origin);
  storage.set(legacyKey, JSON.stringify({
    scope: dest.scope, enabled: true, albumIds: ["camera"], folderId: "12", tags: ["phone"], chargingOnly: true,
  }));
  // Reactivating loads and persists the seeded wifiOnly value once.
  stopCameraBackup();
  const migratedDest = activateCameraBackup(origin, token, library);
  assert.equal(calls.at(-1).config.wifiOnly, true);
  assert.equal(JSON.parse(storage.getString(legacyKey)).wifiOnly, true);

  // Toggling global cache/wifi afterwards does NOT alter camera backup's wifiOnly on next activation.
  storage.set("cache/wifi", "no");
  stopCameraBackup();
  const afterToggleDest = activateCameraBackup(origin, token, library);
  assert.equal(loadCameraBackupConfig(afterToggleDest).wifiOnly, true);
  assert.equal(calls.at(-1).config.wifiOnly, true);

  // Saving an explicit camera backup Wi-Fi preference decouples it from global cache/wifi.
  storage.set("cache/wifi", "yes");
  saveCameraBackupConfig(afterToggleDest, { ...enabled, wifiOnly: false });
  assert.equal(calls.at(-1).config.wifiOnly, false);
  assert.equal(storage.getString("cache/wifi"), "yes");

  storage.set("cache/wifi", "no");
  saveCameraBackupConfig(afterToggleDest, { ...enabled, wifiOnly: true });
  assert.equal(calls.at(-1).config.wifiOnly, true);
  assert.equal(calls.at(-1).config.chargingOnly, true);
  assert.equal(storage.getString("cache/wifi"), "no");

  saveCameraBackupConfig(afterToggleDest, { ...enabled, enabled: false });
  assert.deepEqual(calls.at(-1), { config: null, credential: "" });
  saveCameraBackupConfig(afterToggleDest, enabled);
  forgetCameraBackup(origin);
  assert.equal(calls.at(-1).config, null);
  assert.equal(loadCameraBackupConfig(migratedDest).enabled, false);
  assert.equal(saveCameraBackupConfig(afterToggleDest, enabled), false);
});

test("shows native receipt counts and structured failure diagnostics cleanly", async t => {
  t.after(() => setNativeModuleForTests(undefined));
  setNativeModuleForTests({
    cameraBackupStatus: async scope => {
      assert.equal(scope, "verified");
      return JSON.stringify({
        skipped: 1,
        pending: 2,
        failed: 3,
        pausedReason: "wifi",
        failureReasons: { network: 2, too_large: 1, storage_full: 1, bogus_code: 1 },
        recentFailures: [
          { id: "image:9", label: "BIG.MOV", reason: "too_large", failedAt: 1700000000000 },
          { id: "image:8", label: "IMG_0008.JPG", reason: "unexpected", failedAt: 1699999999000 },
          { id: "image:7", label: "DISK.JPG", reason: "storage_full", failedAt: 1699999998000 },
        ],
        lastError: { reason: "network", at: 1700000001000 },
      });
    },
  });
  const status = await readCameraBackupStatus("verified");
  assert.equal(status.summary.backedUp, 0);
  assert.equal(status.summary.failed, 3);
  assert.equal(status.summary.skipped, 1);
  assert.equal(status.summary.pending, 2);
  assert.equal(status.pausedReason, "wifi");
  assert.equal(status.running, false);
  assert.deepEqual(status.failureReasons, { network: 2, too_large: 1, storage_full: 1, unknown: 1 });
  assert.deepEqual(status.recentFailures, [
    { id: "image:9", label: "BIG.MOV", reason: "too_large", failedAt: 1700000000000 },
    { id: "image:8", label: "IMG_0008.JPG", reason: "unknown", failedAt: 1699999999000 },
    { id: "image:7", label: "DISK.JPG", reason: "storage_full", failedAt: 1699999998000 },
  ]);
  assert.deepEqual(status.lastError, { reason: "network", at: 1700000001000 });
});

test("remains backward-compatible when native status omits diagnostics fields", async t => {
  t.after(() => setNativeModuleForTests(undefined));
  setNativeModuleForTests({
    cameraBackupStatus: async () => JSON.stringify({ backedUp: 5, skipped: 2, failed: 0, pending: 0 }),
  });
  const status = await readCameraBackupStatus("legacy");
  assert.deepEqual(status.summary, { backedUp: 5, skipped: 2, failed: 0, pending: 0 });
  assert.deepEqual(status.failureReasons, {});
  assert.deepEqual(status.recentFailures, []);
  assert.equal(status.lastError, null);
});

test("offline disable stops scheduled backup while preserving saved albums, folder, tags and policies", t => {
  const calls = bridge(t);
  const dest = activateCameraBackup(origin, token, library);
  const rich = { ...enabled, wifiOnly: true, chargingOnly: true, folderId: "folder-99", tags: ["phone", "trip"] };
  saveCameraBackupConfig(dest, rich);
  stopCameraBackup();
  assert.equal(savedCameraBackupEnabled(origin), true);

  assert.equal(disableCameraBackupOffline(origin), true);
  assert.equal(savedCameraBackupEnabled(origin), false);
  assert.equal(calls.at(-1).config, null);

  // Reconnecting does not auto-restart, and all saved preferences are preserved.
  const reconnected = activateCameraBackup(origin, token, library);
  assert.equal(calls.at(-1).config, null);
  const restored = loadCameraBackupConfig(reconnected);
  assert.deepEqual(restored, { ...rich, enabled: false });
});

test("forgetCameraBackup still wipes saved configuration for explicit unpair flows", t => {
  const calls = bridge(t);
  const dest = activateCameraBackup(origin, token, library);
  saveCameraBackupConfig(dest, enabled);
  stopCameraBackup();
  assert.equal(savedCameraBackupEnabled(origin), true);
  forgetCameraBackup(origin);
  assert.equal(savedCameraBackupEnabled(origin), false);
  const reconnected = activateCameraBackup(origin, token, library);
  assert.equal(calls.at(-1).config, null);
  assert.deepEqual(loadCameraBackupConfig(reconnected), DEFAULT_CAMERA_BACKUP_CONFIG);
});

test("verified reconnection starts the native scanner without opening settings", t => {
  const scans = [];
  t.after(() => {
    forgetCameraBackup(origin);
    setNativeModuleForTests(undefined);
  });
  setNativeModuleForTests({
    configureCameraBackup: () => true,
    runCameraBackup: async scope => { scans.push(scope); return true; },
  });
  const dest = activateCameraBackup(origin, token, library);
  assert.deepEqual(scans, []);
  saveCameraBackupConfig(dest, enabled);
  stopCameraBackup();
  activateCameraBackup(origin, token, library);
  activateCameraBackup(origin, token, library);
  assert.deepEqual(scans, [dest.scope]);
});

test("active-only status monitor runs zero intervals when idle and polls only while running", async () => {
  let nextId = 1;
  const activeTimers = new Map();
  let setIntervalCalls = 0;
  let clearIntervalCalls = 0;
  const fakeTimers = {
    setInterval(fn, ms) {
      setIntervalCalls++;
      assert.equal(ms, 3000);
      const id = nextId++;
      activeTimers.set(id, fn);
      return id;
    },
    clearInterval(id) {
      clearIntervalCalls++;
      activeTimers.delete(id);
    },
  };

  const makeStatus = (running, pending = 0) => ({
    summary: { backedUp: 1, skipped: 0, failed: 0, pending },
    pausedReason: null,
    running,
    failureReasons: {},
    recentFailures: [],
    lastError: null,
  });

  // Case 1: idle on mount -> 1 initial read, 0 intervals scheduled.
  let current = makeStatus(false, 0);
  const seen = [];
  let reads = 0;
  const monitor = startCameraBackupStatusMonitor("scope-1", (s) => seen.push(s), {
    timers: fakeTimers,
    readStatus: async () => { reads++; return current; },
  });
  await Promise.resolve();
  assert.equal(reads, 1);
  assert.equal(seen.length, 1);
  assert.equal(setIntervalCalls, 0);
  assert.equal(activeTimers.size, 0);

  // Case 2: manual pass starts -> polling activates immediately, then stops as soon as idle.
  current = makeStatus(true, 4);
  monitor.markActive();
  assert.equal(setIntervalCalls, 1);
  assert.equal(activeTimers.size, 1);
  const tick = [...activeTimers.values()][0];
  tick();
  await Promise.resolve();
  assert.equal(reads, 2);
  assert.equal(activeTimers.size, 1);

  current = makeStatus(false, 0);
  tick();
  await Promise.resolve();
  assert.equal(reads, 3);
  assert.equal(activeTimers.size, 0);
  assert.equal(clearIntervalCalls, 1);
  monitor.stop();

  // Case 3: running detected on mount -> starts 3s interval and clears on stop().
  current = makeStatus(true, 10);
  const runningMonitor = startCameraBackupStatusMonitor("scope-2", () => {}, {
    timers: fakeTimers,
    readStatus: async () => current,
  });
  await Promise.resolve();
  assert.equal(setIntervalCalls, 2);
  assert.equal(activeTimers.size, 1);
  runningMonitor.stop();
  assert.equal(activeTimers.size, 0);

  // Case 4: monitor recreated right after persist() while a manual pass is in flight
  // and before native reports running=true -> keeps polling until inFlight settles.
  let manualInFlight = true;
  current = makeStatus(false, 0);
  const recreatedMonitor = startCameraBackupStatusMonitor("scope-3", () => {}, {
    timers: fakeTimers,
    isActive: () => manualInFlight,
    readStatus: async () => current,
  });
  await Promise.resolve();
  assert.equal(activeTimers.size, 1);
  // Even after initial read returns running=false, polling stays active while manual pass is in flight.
  const recreatedTick = [...activeTimers.values()][0];
  recreatedTick();
  await Promise.resolve();
  assert.equal(activeTimers.size, 1);
  // Once the manual pass promise settles and status is idle, polling stops immediately.
  manualInFlight = false;
  await recreatedMonitor.refresh();
  assert.equal(activeTimers.size, 0);
  recreatedMonitor.stop();
});

test("openAppSettings forwards to native bridge and falls back cleanly when unavailable", async t => {
  t.after(() => setNativeModuleForTests(undefined));
  setNativeModuleForTests(null);
  assert.equal(await openAppSettings(), false);
  let called = 0;
  setNativeModuleForTests({
    openAppSettings: async () => { called++; return true; },
  });
  assert.equal(await openAppSettings(), true);
  assert.equal(called, 1);
});
