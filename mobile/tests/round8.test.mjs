import assert from "node:assert/strict";
import test from "node:test";
import { PhoenixClient, TransferFailure, TransferSessionStalled } from "../src/ui/api.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { MAX_UPLOAD_ATTEMPTS, OfflineLibrary } from "../src/ui/offline.ts";

function movie(n) {
  return {
    transferPath: `uploads/12345678-1234-1234-1234-${String(n).padStart(12, "0")}.transfer`,
    filename: `movie-${n}.mov`,
    mimeType: "video/quicktime",
    dataBase64: "",
  };
}

test("unknown native errors and malformed upload replies use the no-progress budget", async t => {
  t.after(() => setNativeModuleForTests(undefined));
  const cases = [
    "Invalid upload offset.",
    "Unexpected upload response.",
    "Transfer interrupted (-1011).",
    "Transfer interrupted (-1017).",
    "Transfer interrupted (-999).",
    "Transfer interrupted (-1100).",
    "Transfer interrupted (-1101).",
    "Could not stage the next upload piece.",
    "Unknown failure",
  ].map(transferError => async () => JSON.stringify({ transferError }));
  cases.push(
    async () => { throw Error("Unrecognized bridge rejection"); },
    async () => "bad JSON",
    async () => JSON.stringify({ status: 200, body: "bad JSON" }),
    async () => JSON.stringify({ status: 200, body: '{"status":"success","data":{}}' }),
    async () => JSON.stringify({ status: 0, body: "" }),
  );
  for (const [i, reply] of cases.entries()) {
    const server = "http://localhost:47800/" + i;
    const client = new PhoenixClient(server, "");
    const key = await new OfflineLibrary(server).enqueueUpload(movie(i));
    let calls = 0;
    setNativeModuleForTests({ uploadFile: async () => { calls++; return reply(); } });
    for (let n = 1; n < MAX_UPLOAD_ATTEMPTS; n++) {
      await assert.rejects(new OfflineLibrary(server).flush(client), TransferFailure);
      assert.equal(new OfflineLibrary(server).queue[0].attempts, n);
    }
    await new OfflineLibrary(server).flush(client);
    const restored = new OfflineLibrary(server);
    await restored.flush(client);
    assert.equal(calls, MAX_UPLOAD_ATTEMPTS);
    assert.match(restored.uploadStatus(key).error, /Retry|Import it again/);
  }
});

function memory() {
  const data = new Map();
  return { getString: key => data.get(key), set: (key, value) => data.set(key, value), remove: key => data.delete(key) };
}

test("a session stall pauses uploads across polls and relaunch while metadata keeps syncing", async t => {
  t.mock.timers.enable({ apis: ["Date"], now: 1_800_000_000_000 });
  t.after(() => setNativeModuleForTests(undefined));
  const server = "http://localhost:47801";
  const kv = memory();
  const lib = new OfflineLibrary(server, kv);
  lib.enqueueEdit("before", { star: 3 });
  const first = await lib.enqueueUpload(movie(1));
  const next = await lib.enqueueUpload(movie(2));
  lib.enqueueEdit("after", { star: 5 });
  const client = new PhoenixClient(server, "");
  const sent = [];
  setNativeModuleForTests({
    uploadFile: async (_url, _token, path) => {
      sent.push(path);
      return JSON.stringify({ transferError: "Background transfer stalled." });
    },
  });
  const writer = {
    uploadItem: client.uploadItem.bind(client),
    updateItem: async id => { sent.push(id); return null; },
  };
  await lib.flush(writer);
  assert.deepEqual(sent, ["before", movie(1).transferPath, "after"]);
  const restored = new OfflineLibrary(server, kv);
  restored.enqueueEdit("later", { star: 2 });
  for (let i = 0; i < 3; i++) {
    t.mock.timers.tick(15_000);
    await restored.flush(writer);
  }
  assert.deepEqual(sent, ["before", movie(1).transferPath, "after", "later"]);
  assert.equal(restored.queue.length, 2);
  assert.match(restored.uploadStatus(first).error, /stalled.*Retry/);
  assert.deepEqual(restored.uploadStatus(next), { status: "queued" });
  assert.equal(restored.queue[1].attempts, undefined);
  t.mock.timers.tick(15_000);
  await restored.flush(writer);
  assert.deepEqual(sent.slice(4), [movie(2).transferPath]);
  assert.match(restored.uploadStatus(next).error, /stalled.*Retry/);
});

test("manual upload Retry clears the session pause immediately", async () => {
  const lib = new OfflineLibrary("retry-stall", memory());
  const first = await lib.enqueueUpload(movie(1));
  await lib.enqueueUpload(movie(2));
  await lib.flush({ uploadItem: async () => { throw new TransferSessionStalled("stalled"); } });
  await lib.retry(first);
  const sent = [];
  await lib.flush({ uploadItem: async upload => { sent.push(upload.filename); return null; } });
  assert.deepEqual(sent, ["movie-1.mov", "movie-2.mov"]);
  assert.deepEqual(lib.queue, []);
});

test("Retry requeues a parked row immediately during another upload", async () => {
  const server = "http://localhost:47802";
  const lib = new OfflineLibrary(server);
  const first = await lib.enqueueUpload(movie(1));
  await lib.flush({ uploadItem: async () => { throw Error("rejected"); } });
  assert.equal(lib.uploadStatus(first).status, "failed");
  await lib.enqueueUpload(movie(2));
  const started = Promise.withResolvers();
  const finish = Promise.withResolvers();
  const replay = lib.flush({
    uploadItem: async () => {
      started.resolve();
      return finish.promise;
    },
  });
  await started.promise;
  try {
    const retried = lib.retry(first);
    assert.equal(new OfflineLibrary(server).uploadStatus(first).status, "queued");
    await retried;
  } finally {
    finish.resolve(null);
    await replay;
  }
  assert.equal(lib.queue.length, 1);
  assert.equal(lib.uploadStatus(first).status, "queued");
});

test("Retry runs a fresh pass after an in-flight replay has passed the failed row", async () => {
  const lib = new OfflineLibrary("retry-past-cursor", memory());
  const first = await lib.enqueueUpload(movie(1));
  await lib.flush({ uploadItem: async () => { throw Error("rejected"); } });
  await lib.enqueueUpload(movie(2));
  const started = Promise.withResolvers();
  const finish = Promise.withResolvers();
  const sent = [];
  const writer = {
    uploadItem: async upload => {
      sent.push(upload.filename);
      if (upload.filename === "movie-2.mov") {
        started.resolve();
        await finish.promise;
      }
      return null;
    },
  };
  const active = lib.flush(writer);
  await started.promise;
  await lib.retry(first);
  const retry = lib.flush(writer);
  assert.deepEqual(sent, ["movie-2.mov"]);
  finish.resolve();
  await Promise.all([active, retry]);
  assert.deepEqual(sent, ["movie-2.mov", "movie-1.mov"]);
  assert.deepEqual(lib.queue, []);
});
