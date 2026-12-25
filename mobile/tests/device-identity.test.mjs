import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { PhoenixClient, mediaBytes, mediaPath } from "../src/ui/api.ts";
import {
  DEVICE_ID_HEADER,
  DEVICE_ID_MAX_LEN,
  DEVICE_ID_STORAGE_KEY,
  DEVICE_NAME_HEADER,
  DEVICE_NAME_MAX_LEN,
  deviceIdentityHeaders,
  generateDeviceId,
  resetDeviceIdentityCacheForTests,
  resolveDeviceIdentity,
  sanitizeDeviceHeader,
} from "../src/ui/deviceIdentity.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";

function memoryKv() {
  const map = new Map();
  return {
    map,
    getString: (k) => map.get(k),
    set: (k, v) => { map.set(k, v); },
    remove: (k) => map.delete(k),
  };
}

const SERVER = "http://127.0.0.1:41595";

test("sanitizeDeviceHeader strips control chars, normalizes smart punctuation, removes non-ASCII, and enforces max length", () => {
  assert.equal(sanitizeDeviceHeader("  Fred\u2019s\tiPhone\r\n16\u0000  ", DEVICE_NAME_MAX_LEN), "Fred's iPhone 16");
  assert.equal(sanitizeDeviceHeader("Studio \u201CPro\u201D \u2014 iPad \u{1F4F1}", DEVICE_NAME_MAX_LEN), 'Studio "Pro" - iPad');
  assert.equal(sanitizeDeviceHeader("\u0001\u0002\u007f\u3042", DEVICE_NAME_MAX_LEN), "");
  assert.equal(sanitizeDeviceHeader("A".repeat(200), DEVICE_NAME_MAX_LEN).length, 64);
  assert.equal(sanitizeDeviceHeader("B".repeat(200), DEVICE_ID_MAX_LEN).length, 128);
});

test("resolveDeviceIdentity persists a stable per-install UUID and prefers native identity when present", () => {
  const kv = memoryKv();
  let genCalls = 0;
  const first = resolveDeviceIdentity(kv, () => null, () => {
    genCalls++;
    return generateDeviceId();
  });
  assert.equal(genCalls, 1);
  assert.match(first.id, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  assert.ok(first.name.length > 0 && first.name.length <= DEVICE_NAME_MAX_LEN);
  assert.equal(kv.getString(DEVICE_ID_STORAGE_KEY), first.id);

  // Subsequent calls reuse the persisted UUID without regenerating.
  const second = resolveDeviceIdentity(kv, () => null, () => {
    genCalls++;
    return "should-not-be-called";
  });
  assert.equal(genCalls, 1);
  assert.equal(second.id, first.id);

  // When native supplies deviceIdentity(), JS adopts the exact same ID and sanitized model name.
  const fromNative = resolveDeviceIdentity(
    kv,
    () => ({ id: "native-uuid-42\n", name: "Fred\u2019s iPhone 16 Pro \u{1F4F1}" }),
  );
  assert.equal(fromNative.id, "native-uuid-42");
  assert.equal(fromNative.name, "Fred's iPhone 16 Pro");
  assert.equal(kv.getString(DEVICE_ID_STORAGE_KEY), "native-uuid-42");
});

test("deviceIdentityHeaders attaches X-Suzaku-Device-* only for authenticated requests", () => {
  const kv = memoryKv();
  assert.deepEqual(deviceIdentityHeaders("", kv, () => null), {});
  assert.deepEqual(deviceIdentityHeaders("   ", kv, () => null), {});

  const headers = deviceIdentityHeaders("secret-tok", kv, () => ({
    id: "dev-123",
    name: "Google Pixel 9",
  }));
  assert.deepEqual(headers, {
    [DEVICE_ID_HEADER]: "dev-123",
    [DEVICE_NAME_HEADER]: "Google Pixel 9",
  });
});

test("PhoenixClient and mediaBytes send X-Suzaku-Device-Id and X-Suzaku-Device-Name on authenticated JS requests", async () => {
  const origFetch = globalThis.fetch;
  const seenHeaders = [];
  globalThis.fetch = async (url, init) => {
    seenHeaders.push({ url: String(url), headers: init?.headers ?? {} });
    if (String(url).includes("/api/item/thumbnail")) {
      return new Response(new Uint8Array([1, 2, 3, 4]), { status: 200 });
    }
    return new Response(JSON.stringify({ status: "success", data: { pageCount: 3 } }), {
      status: 200,
      headers: { "Content-Type": "application/json" },
    });
  };
  setNativeModuleForTests({
    deviceIdentity: () => JSON.stringify({ id: "install-uuid-777", name: "Studio iPad" }),
  });
  resetDeviceIdentityCacheForTests();

  try {
    const client = new PhoenixClient(SERVER, "pair-token");
    await client.pdfInfo("item-1");
    await mediaBytes(
      `${SERVER}/api/item/thumbnail?id=item-1`,
      "pair-token",
      mediaPath(SERVER, "item-1", "thumbnail"),
      false,
      { readCacheBytes: async () => null, writeCacheBytes: async () => false },
    );

    // Unauthenticated call must not attach device identity headers.
    const anonClient = new PhoenixClient(SERVER, "");
    await anonClient.pdfInfo("item-1");

    assert.equal(seenHeaders.length, 3);
    for (const call of seenHeaders.slice(0, 2)) {
      assert.equal(call.headers["Authorization"], "Bearer pair-token");
      assert.equal(call.headers[DEVICE_ID_HEADER], "install-uuid-777");
      assert.equal(call.headers[DEVICE_NAME_HEADER], "Studio iPad");
    }
    assert.equal(seenHeaders[2].headers["Authorization"], undefined);
    assert.equal(seenHeaders[2].headers[DEVICE_ID_HEADER], undefined);
    assert.equal(seenHeaders[2].headers[DEVICE_NAME_HEADER], undefined);
  } finally {
    globalThis.fetch = origFetch;
    setNativeModuleForTests(undefined);
    resetDeviceIdentityCacheForTests();
  }
});

test("resolveDeviceIdentity refreshes once native transitions resolved: false -> true and latches afterward", () => {
  let nativeCalls = 0;
  let state = { id: "ios-install-1", name: "iPhone", resolved: false };
  setNativeModuleForTests({
    deviceIdentity: () => {
      nativeCalls++;
      return JSON.stringify(state);
    },
  });
  resetDeviceIdentityCacheForTests();

  try {
    // Before iOS MainActor finishes reading UIDevice.current.name, JS uses the fallback
    // without permanently latching it.
    const first = resolveDeviceIdentity();
    assert.equal(first.id, "ios-install-1");
    assert.equal(first.name, "iPhone");
    assert.equal(nativeCalls, 1);

    // Still unresolved -> re-queries native.
    const second = resolveDeviceIdentity();
    assert.equal(second.name, "iPhone");
    assert.equal(nativeCalls, 2);

    // Once MainActor finishes and marks resolved: true, JS picks up the final name and latches it.
    state = { id: "ios-install-1", name: "Studio iPhone 16 Pro", resolved: true };
    const third = resolveDeviceIdentity();
    assert.equal(third.id, "ios-install-1");
    assert.equal(third.name, "Studio iPhone 16 Pro");
    assert.equal(nativeCalls, 3);

    // Subsequent calls use the latched identity without re-crossing the bridge.
    const fourth = resolveDeviceIdentity();
    assert.equal(fourth.name, "Studio iPhone 16 Pro");
    assert.equal(nativeCalls, 3);
  } finally {
    setNativeModuleForTests(undefined);
    resetDeviceIdentityCacheForTests();
  }
});

test("iOS PrivacyInfo.xcprivacy declares NSPrivacyAccessedAPICategoryUserDefaults with CA92.1", () => {
  const privacy = readFileSync(new URL("../ios/NitroUI/PrivacyInfo.xcprivacy", import.meta.url), "utf8");
  assert.match(privacy, /<string>NSPrivacyAccessedAPICategoryUserDefaults<\/string>/);
  assert.match(
    privacy,
    /<string>NSPrivacyAccessedAPICategoryUserDefaults<\/string>[\s\S]*?<string>CA92\.1<\/string>/,
  );
});
