import assert from "node:assert/strict";
import test from "node:test";
import {
  activateCameraBackup,
  DEFAULT_CAMERA_BACKUP_CONFIG,
  forgetCameraBackup,
  loadCameraBackupConfig,
  normalizeBackupTags,
  readCameraBackupStatus,
  saveCameraBackupConfig,
  savedCameraBackupEnabled,
  stopCameraBackup,
  syncCameraBackup,
} from "../src/ui/cameraBackup.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { normalizeLibraryInfo } from "../src/ui/protocol.ts";
import { storage, profileIdForOrigin } from "../src/ui/storage.ts";

const origin = "https://photos.test";
const other = "https://other.test";
const library = "a".repeat(64);
const token = "profile-fixture";
const enabled = {
  ...DEFAULT_CAMERA_BACKUP_CONFIG, enabled: true, albumIds: ["camera", "video"],
  chargingOnly: true, folderId: "12", tags: ["phone"],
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

test("network gates, disabling and removal revoke background work independently of queue state", t => {
  const calls = bridge(t);
  const dest = activateCameraBackup(origin, token, library);
  saveCameraBackupConfig(dest, enabled);
  storage.set("cache/wifi", "yes");
  syncCameraBackup();
  assert.equal(calls.at(-1).config.wifiOnly, true);
  assert.equal(calls.at(-1).config.chargingOnly, true);
  saveCameraBackupConfig(dest, { ...enabled, enabled: false });
  assert.deepEqual(calls.at(-1), { config: null, credential: "" });
  saveCameraBackupConfig(dest, enabled);
  forgetCameraBackup(origin);
  assert.equal(calls.at(-1).config, null);
  assert.equal(loadCameraBackupConfig(dest).enabled, false);
  assert.equal(saveCameraBackupConfig(dest, enabled), false);
});

test("shows native receipt counts without deriving success from disappeared or discarded queue entries", async t => {
  t.after(() => setNativeModuleForTests(undefined));
  setNativeModuleForTests({
    cameraBackupStatus: async scope => {
      assert.equal(scope, "verified");
      return JSON.stringify({ skipped: 1, pending: 2, failed: 3, pausedReason: "wifi" });
    },
  });
  const { summary, pausedReason } = await readCameraBackupStatus("verified");
  assert.equal(summary.backedUp, 0);
  assert.equal(summary.failed, 3);
  assert.equal(summary.skipped, 1);
  assert.equal(summary.pending, 2);
  assert.equal(pausedReason, "wifi");
});

test("offline opt-out prevents automatic restart after a verified reconnect", t => {
  const calls = bridge(t);
  const dest = activateCameraBackup(origin, token, library);
  saveCameraBackupConfig(dest, enabled);
  stopCameraBackup();
  assert.equal(savedCameraBackupEnabled(origin), true);
  forgetCameraBackup(origin);
  assert.equal(savedCameraBackupEnabled(origin), false);
  activateCameraBackup(origin, token, library);
  assert.equal(calls.at(-1).config, null);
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
