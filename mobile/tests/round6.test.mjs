import assert from "node:assert/strict";
import test from "node:test";
import { changes, editMatches, reconcileHistory, undoChange } from "../src/ui/batch.ts";
import { storage } from "../src/ui/storage.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { OfflineLibrary, MAX_UPLOAD_ATTEMPTS, applyItemUpdate } from "../src/ui/offline.ts";
import { intent } from "../src/ui/listDelta.ts";
import { PhoenixClient, NetworkError } from "../src/ui/api.ts";

const status = (id, state) => ({
  changeSetId: "batch-" + id,
  status: state,
  action: "seen",
  total: 42,
  changed: 42,
  done: state === "running" ? 3 : 42,
  createdAt: Date.now(),
  updatedAt: Date.now(),
});
test("a batch persists its draft before POST, then its real ID before polling; a reconnect settles lost progress", async (t) => {
  setNativeModuleForTests({ choose: async () => "Mark seen" });
  t.after(() => setNativeModuleForTests(undefined));
  const serverUrl = "r6-batch";
  const store = {
    serverUrl,
    libraryStats: { batchStatusVersion: 1 },
    updateMatching: async (query, report) => {
      if (!query.expected) return { count: 42, changed: 42 };
      assert.equal(changes(serverUrl)[0].request.action, "seen");
      report(status("a", "running"));
      assert.equal(changes(serverUrl)[0].id, "batch-a");
      throw new NetworkError("offline");
    },
  };
  await editMatches(store, { scope: "all" }, undefined, "Mark seen");
  assert.equal(changes(serverUrl)[0].phase, "checking");
  const source = {
    changeSetHistory: async () => [status("b", "partial")],
    changeSetStatus: async () => status("a", "complete"),
  };
  await reconcileHistory(serverUrl, source);
  const recovered = changes(serverUrl).find((r) => r.id === "batch-a");
  assert.equal(recovered.phase, undefined);
  assert(!recovered.partial);
  assert.equal(recovered.scope, "All Files");
  assert.equal(changes(serverUrl).length, 1);
  let undos = 0;
  await undoChange(
    { ...store, batchStatus: async () => status("a", "running"), undoBatch: async () => undos++ },
    recovered,
  );
  assert.equal(undos, 0);
  await reconcileHistory(serverUrl, {
    changeSetHistory: async () => [status("a", "undone"), status("b", "failed")],
  });
  assert.deepEqual(changes(serverUrl), []);
});
test("a kill before receiving the batch ID reconciles only the provisional row and ignores other devices", async () => {
  const at = Date.now();
  storage.set(
    "changes/v1/killed",
    JSON.stringify([
      {
        id: "request-" + at,
        phase: "running",
        scope: "Coastlines",
        label: "Mark seen",
        changed: 0,
        at,
        request: { action: "seen", changed: 42, startedAt: at },
      },
    ]),
  );
  const source = {
    changeSetHistory: async () => [status("a", "complete"), { ...status("b", "running"), action: "rate:3" }],
  };
  await reconcileHistory("killed", source);
  await reconcileHistory("killed", source);
  const rows = changes("killed");
  assert.equal(rows.length, 1);
  assert.equal(rows.find((r) => r.id === "batch-a").scope, "Coastlines");
  assert(!rows.some((r) => r.id === "batch-b"));
});
test("4,096 separate list intents compress and drain in bounded groups with page checkpoints", async (t) => {
  const map = new Map();
  let commits = 0;
  const kv = {
    set(k, v) {
      map.set(k, v);
      if (k.endsWith("/queue")) commits++;
    },
    getString: (k) => map.get(k),
    remove: (k) => map.delete(k),
  };
  const lib = new OfflineLibrary("drain", kv);
  lib.enqueueEdits(
    Array.from({ length: 4096 }, (_, i) => ({
      id: String(i),
      update: intent({ tags: [] }, { tags: ["new"] }),
    })),
  );
  const encoded = [...map].find(([k]) => k.endsWith("/queue"))[1];
  assert.equal(JSON.parse(encoded).length, 1);
  let active = 0,
    peak = 0,
    requests = 0;
  const start = performance.now();
  await lib.flush({
    updateItem: async (id, patch) => {
      assert.deepEqual(patch.addTags, ["new"]);
      peak = Math.max(++active, peak);
      requests++;
      await Promise.resolve();
      active--;
      return null;
    },
  });
  t.diagnostic("Replay with immediate mock responses took " + (performance.now() - start).toFixed(1) + " ms");
  assert.equal(requests, 4096);
  assert.equal(peak, 4);
  assert.equal(commits, 1 + 4096 / 256);
  assert.equal(new OfflineLibrary("drain", kv).queue.length, 0);
});
test("persistent 409s and receipt errors stop after bounded attempts and can be retried", async (t) => {
  t.after(() => setNativeModuleForTests(undefined));
  for (const reason of [
    "409",
    "Could not read the transfer receipt.",
    "Upload offset still changing. Retrying automatically.",
  ]) {
    const server = "http://localhost:4488/" + reason.length;
    let calls = 0;
    const path = "uploads/12345678-1234-1234-1234-123456789abc.transfer";
    const lib = new OfflineLibrary(server);
    const key = await lib.enqueueUpload({
      transferPath: path,
      dataBase64: "",
      filename: "photo.heic",
      mimeType: "image/heic",
    });
    setNativeModuleForTests({
      uploadFile: async () => {
        calls++;
        if (reason === "409") return JSON.stringify({ status: 409, body: "" });
        throw Error(reason);
      },
    });
    const client = new PhoenixClient(server, "");
    for (let i = 1; i < MAX_UPLOAD_ATTEMPTS; i++) await assert.rejects(lib.flush(client), NetworkError);
    await lib.flush(client);
    await lib.flush(client);
    assert.equal(calls, MAX_UPLOAD_ATTEMPTS);
    assert.match(lib.queue[0].error, /Retry/);
    lib.retry(key);
    assert.equal(lib.queue[0].attempts, 0);
  }
});
test("case-only tag replacements remove the old spelling before adding the new one", () => {
  const item = { tags: ["cosplay", "other"] };
  const patch = intent(item, { tags: ["Cosplay", "other"] });
  assert.deepEqual(patch, { addTags: ["Cosplay"], removeTags: ["cosplay"] });
  assert.deepEqual(applyItemUpdate(item, patch).tags, ["other", "Cosplay"]);
});
