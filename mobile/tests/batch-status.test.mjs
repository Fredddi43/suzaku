// Batch edits that the desktop applies in a worker (`batchStatusVersion`), list deltas, copy
// options and the capability fields, against a fake server. Older desktops keep the
// synchronous contract.

import assert from "node:assert/strict";
import test from "node:test";
import { CATALOGS, SUPPORTED_LOCALES, setActiveLocale } from "../src/i18n/core.ts";
import { PhoenixClient } from "../src/ui/api.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { normalizeLibraryInfo, SuzakuApiError } from "../src/ui/protocol.ts";
import { findLostEdit, pollChangeSet } from "../src/ui/changeset.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";

const status = (over = {}) => ({
  changeSetId: "batch-A",
  status: "running",
  action: "seen",
  total: 300000,
  done: 0,
  changed: 0,
  skipped: 0,
  error: null,
  createdAt: 1000,
  updatedAt: 1000,
  ...over,
});
const clock = () => {
  let at = 0;
  return { now: () => at, sleep: async (ms) => { at += ms; }, slept: () => at };
};

/** A fake desktop: `routes` answer by "METHOD /path"; a thrown error is a dropped connection. */
function fakeServer(t, info, routes) {
  const original = globalThis.fetch;
  t.after(() => {
    globalThis.fetch = original;
  });
  const calls = [];
  globalThis.fetch = async (url, options = {}) => {
    const u = new URL(url);
    const key = (options.method ?? "GET") + " " + u.pathname;
    const body = options.body ? JSON.parse(options.body) : undefined;
    calls.push({ key, body, query: Object.fromEntries(u.searchParams) });
    if (key === "GET /health") return Response.json({ ok: true });
    if (key === "GET /api/library/info") return Response.json({ status: "success", data: { mobileDirectory: true, folders: [], mobileSearchVersion: 2, ...info } });
    if (key === "GET /api/item/list") return Response.json({ status: "success", data: [] });
    const route = routes[key];
    if (!route) return Response.json({ status: "error", error: "no route " + key }, { status: 404 });
    const reply = await route(body, u);
    if (reply instanceof Response) return reply;
    return Response.json({ status: "success", data: reply });
  };
  return calls;
}
const connect = async (t, info, routes) => {
  const calls = fakeServer(t, info, routes);
  const client = new PhoenixClient("http://127.0.0.1:18888", "");
  const snap = await client.snapshot(5);
  calls.length = 0;
  return { client, calls, snap };
};
const queue = (...replies) => {
  const rows = [...replies];
  return async () => {
    const next = rows.length > 1 ? rows.shift() : rows[0];
    if (next instanceof Error) throw next;
    return next;
  };
};

test("capability fields are parsed, HEIC output is never offered, and a configured Bonjour name wins", () => {
  const stats = normalizeLibraryInfo({
    name: "Library",
    discoveryName: "Studio Mac",
    batchStatusVersion: 1,
    listDeltaVersion: 1,
    imageCopyFormats: ["jpg", "png", "webp", "heic", "raw"],
    removeLocation: true,
  });
  assert.equal(stats.name, "Studio Mac");
  assert.equal(stats.discoveryName, "Studio Mac");
  assert.equal(stats.batchStatusVersion, 1);
  assert.equal(stats.listDeltaVersion, 1);
  assert.deepEqual(stats.imageCopyFormats, ["jpg", "png", "webp"]);
  assert.equal(stats.removeLocation, true);
  const old = normalizeLibraryInfo({ name: "Library", discoveryName: null });
  assert.equal(old.name, "Library");
  for (const key of ["discoveryName", "batchStatusVersion", "listDeltaVersion", "imageCopyFormats", "removeLocation"])
    assert.equal(key in old, false, key);
});

test("offline sessions remember the capabilities", () => {
  const map = new Map();
  const open = () =>
    new OfflineLibrary("https://caps.test", {
      getString: (key) => map.get(key),
      set: (key, v) => map.set(key, v),
      remove: (key) => map.delete(key),
    });
  open().setSummary(
    normalizeLibraryInfo({
      name: "Library", discoveryName: "Studio Mac", batchStatusVersion: 1, listDeltaVersion: 1,
      imageCopyFormats: ["jpg", "webp"], removeLocation: true,
    }),
  );
  const summary = open().summary;
  assert.equal(summary.batchStatusVersion, 1);
  assert.equal(summary.listDeltaVersion, 1);
  assert.deepEqual(summary.imageCopyFormats, ["jpg", "webp"]);
  assert.equal(summary.removeLocation, true);
  assert.equal(summary.discoveryName, "Studio Mac");
});

test("polling follows progress to complete, failed and partial and reports every status", async () => {
  for (const [last, expected] of [
    [status({ status: "complete", done: 300000, changed: 300000, updatedAt: 9 }), "complete"],
    [status({ status: "failed", done: 0, error: "disk full", updatedAt: 9 }), "failed"],
    [status({ status: "partial", done: 100, error: "could not restore", updatedAt: 9 }), "partial"],
  ]) {
    const { now, sleep } = clock();
    const seen = [];
    const read = queue(status({ done: 12000, updatedAt: 2 }), status({ done: 150000, updatedAt: 3 }), last);
    const done = await pollChangeSet(read, "batch-A", (s) => s.status !== "running", (s) => seen.push(s.done), { now, sleep }, status());
    assert.equal(done.status, expected);
    assert.deepEqual(seen, [0, 12000, 150000, last.done]);
  }
});

test("polling backs off on network errors, rides them out, and gives up after the outage window", async () => {
  const net = new SuzakuApiError("could not reach the server");
  let { now, sleep, slept } = clock();
  const read = queue(net, net, net, status({ status: "complete", updatedAt: 5 }));
  const done = await pollChangeSet(read, "batch-A", (s) => s.status !== "running", undefined, { now, sleep });
  assert.equal(done.status, "complete");
  // 500 ms first poll, then 1 s, 2 s and 4 s of back-off.
  assert.equal(slept(), 500 + 1000 + 2000 + 4000);
  ({ now, sleep } = clock());
  await assert.rejects(
    pollChangeSet(queue(net), "batch-A", () => false, undefined, { now, sleep, outageMs: 20_000 }),
    /could not reach/i,
  );
  // A server answer that is not transient ends the poll at once.
  await assert.rejects(
    pollChangeSet(queue(new SuzakuApiError("forbidden", 403)), "batch-A", () => false, undefined, clock()),
    /forbidden/,
  );
  // A change set the desktop forgot, a stalled one and a vanished session also end it.
  await assert.rejects(pollChangeSet(async () => null, "batch-A", () => false, undefined, clock()), (e) => e.status === 404);
  await assert.rejects(
    pollChangeSet(queue(status()), "batch-A", () => false, undefined, { ...clock(), stallMs: 10_000 }),
    /stopped reporting progress/,
  );
  await assert.rejects(
    pollChangeSet(queue(status()), "batch-A", () => false, undefined, { ...clock(), alive: () => false }),
    /Disconnected/,
  );
});

test("a real edit answers at once and is followed through the status route", async (t) => {
  const { client, calls } = await connect(t, { batchStatusVersion: 1 }, {
    "POST /api/item/update-matching": (body) =>
      body.preview ? { count: 300000, changed: 300000 } : { count: 300000, changed: 300000, changeSetId: "batch-A", status: "running", total: 300000, done: 0 },
    "GET /api/changeset/status": queue(status({ done: 12000, updatedAt: 2 }), status({ status: "complete", done: 300000, changed: 300000, updatedAt: 3 })),
  });
  const preview = await client.updateMatching({ scope: "all", action: "seen", preview: true });
  assert.deepEqual(preview, { count: 300000, changed: 300000 });
  const started = await client.updateMatching({ scope: "all", action: "seen", expected: 300000, expectedChanges: 300000 });
  assert.equal(started.status, "running");
  assert.equal(started.changeSetId, "batch-A");
  assert.equal(started.done, 0);
  assert.equal(calls.filter((c) => c.key === "GET /api/changeset/status").length, 0);
  const seen = [];
  const last = await client.awaitChangeSet("batch-A", (s) => seen.push(s.done), { sleep: async () => {} });
  assert.equal(last.status, "complete");
  assert.deepEqual(seen, [12000, 300000]);
  assert.equal(calls.find((c) => c.key === "GET /api/changeset/status").query.changeSetId, "batch-A");
  // Nothing to change: no change set at all.
  const none = await connect(t, { batchStatusVersion: 1 }, { "POST /api/item/update-matching": () => ({ count: 4, changed: 0 }) });
  assert.deepEqual(await none.client.updateMatching({ scope: "all", action: "seen", expected: 4, expectedChanges: 0 }), { count: 4, changed: 0 });
});

test("a lost reply is recovered from the history of the desktop, and only when it matches", async (t) => {
  const request = { scope: "all", action: "rate", stars: 4, expected: 90, expectedChanges: 80 };
  const history = (rows) => ({
    "POST /api/item/update-matching": () => { throw new TypeError("network down"); },
    "GET /api/changeset/history": () => rows,
  });
  const fresh = Date.now();
  const mine = status({ changeSetId: "batch-NEW", action: "rate:4", total: 80, done: 20, createdAt: fresh + 5 });
  let server = await connect(t, { batchStatusVersion: 1 }, history([mine, status({ changeSetId: "batch-OLD", action: "rate:4", status: "complete", total: 80, createdAt: fresh - 3_600_000 })]));
  const found = await server.client.updateMatching(request);
  assert.equal(found.changeSetId, "batch-NEW");
  assert.equal(found.status, "running");
  assert.equal(found.done, 20);
  assert.equal(server.calls.at(-1).query.limit, "20");
  for (const rows of [
    [], // never reached the desktop
    [{ ...mine, action: "rate:5" }],
    [{ ...mine, total: 81 }],
    [{ ...mine, status: "failed" }],
    [{ ...mine, createdAt: fresh - 3_600_000 }],
  ]) {
    server = await connect(t, { batchStatusVersion: 1 }, history(rows));
    await assert.rejects(server.client.updateMatching(request), /could not reach/i);
  }
  assert.equal(findLostEdit([mine], { action: "rate:4", changed: 80, startedAt: fresh })?.changeSetId, "batch-NEW");
  // An answer that arrived with an HTTP error is never second-guessed, and a preview is never recovered.
  server = await connect(t, { batchStatusVersion: 1 }, {
    "POST /api/item/update-matching": () => Response.json({ status: "error", error: "Another edit is running." }, { status: 409 }),
  });
  await assert.rejects(server.client.updateMatching(request), /Another edit is running/);
  assert.equal(server.calls.some((c) => c.key === "GET /api/changeset/history"), false);
});

test("undo follows the status to undone, reports skipped rows and survives a lost reply", async (t) => {
  const undoing = status({ status: "undoing", total: 50, done: 0, updatedAt: 4 });
  const { client, calls } = await connect(t, { batchStatusVersion: 1 }, {
    "POST /api/changeset/undo": () => undoing,
    "GET /api/changeset/status": queue(status({ status: "undoing", total: 50, done: 20, updatedAt: 5 }), status({ status: "undone", total: 50, done: 50, skipped: 3, updatedAt: 6 })),
  });
  const seen = [];
  assert.equal(await client.undoChangeSet("batch-A", (s) => seen.push(s.done), { sleep: async () => {} }), 3);
  assert.deepEqual(seen, [0, 20, 50]);
  assert.deepEqual(calls[0].body, { changeSetId: "batch-A" });
  // The answer to the undo request was lost, but the desktop is already restoring.
  let lost = await connect(t, { batchStatusVersion: 1 }, {
    "POST /api/changeset/undo": () => { throw new TypeError("network down"); },
    "GET /api/changeset/status": queue(status({ status: "undoing", updatedAt: 5 }), status({ status: "undone", skipped: 0, updatedAt: 6 })),
  });
  assert.equal(await lost.client.undoChangeSet("batch-A", undefined, { sleep: async () => {} }), 0);
  // The request never arrived: the edit is still complete, so the failure is reported.
  lost = await connect(t, { batchStatusVersion: 1 }, {
    "POST /api/changeset/undo": () => { throw new TypeError("network down"); },
    "GET /api/changeset/status": () => status({ status: "complete" }),
  });
  await assert.rejects(lost.client.undoChangeSet("batch-A"), /could not reach/i);
  // Undoing an undone batch answers at once; 409 and a failed undo surface their reason.
  const again = await connect(t, { batchStatusVersion: 1 }, { "POST /api/changeset/undo": () => status({ status: "undone", skipped: 2 }) });
  assert.equal(await again.client.undoChangeSet("batch-A"), 2);
  const conflict = await connect(t, { batchStatusVersion: 1 }, {
    "POST /api/changeset/undo": () => Response.json({ status: "error", error: "Files changed since." }, { status: 409 }),
  });
  await assert.rejects(conflict.client.undoChangeSet("batch-A"), /Files changed since/);
  const partial = await connect(t, { batchStatusVersion: 1 }, {
    "POST /api/changeset/undo": () => undoing,
    "GET /api/changeset/status": () => status({ status: "partial", error: "Disk busy" }),
  });
  await assert.rejects(partial.client.undoChangeSet("batch-A", undefined, { sleep: async () => {} }), /Disk busy/);
});

test("a desktop without batch status keeps the synchronous edit and undo", async (t) => {
  const { client, calls } = await connect(t, {}, {
    "POST /api/item/update-matching": (body) =>
      body.preview ? { count: 9, changed: 9 } : { count: 9, changed: 9, changeSetId: "batch-OLD" },
    "POST /api/changeset/undo": () => ({ undoneOps: 9, skipped: 2 }),
  });
  const reply = await client.updateMatching({ scope: "all", action: "seen", expected: 9, expectedChanges: 9 });
  assert.deepEqual(reply, { count: 9, changed: 9, changeSetId: "batch-OLD" });
  assert.equal(await client.undoChangeSet("batch-OLD"), 2);
  assert.equal(calls.some((c) => c.key.includes("/status") || c.key.includes("/history")), false);
  // A dropped answer is not guessed at without the capability.
  const dropped = await connect(t, {}, { "POST /api/item/update-matching": () => { throw new TypeError("down"); } });
  await assert.rejects(dropped.client.updateMatching({ scope: "all", action: "seen", expected: 9 }), /could not reach/i);
  assert.equal(dropped.calls.some((c) => c.key.includes("history")), false);
  // Assistant change sets are numeric and undo synchronously even on a current desktop.
  const current = await connect(t, { batchStatusVersion: 1 }, { "POST /api/changeset/undo": () => ({ undoneOps: 2 }) });
  assert.equal(await current.client.undoChangeSet("77"), 0);
});

test("list deltas go straight to a desktop that advertises them and are merged for older ones", async (t) => {
  const patch = { removeTags: ["old"], addFolders: ["F1"] };
  for (const supported of [true, false]) {
    const writes = [];
    let reads = 0;
    const { client } = await connect(t, supported ? { listDeltaVersion: 1 } : {}, {
      "GET /api/item/info": () => { reads++; return { id: "a", tags: ["old", "keep"], folders: ["F0"] }; },
      "POST /api/item/update": (body) => { writes.push(body); return { id: "a" }; },
    });
    await client.updateItem("a", patch);
    assert.equal(reads, supported ? 0 : 1);
    assert.deepEqual(writes[0], supported ? { id: "a", ...patch } : { id: "a", tags: ["keep"], folders: ["F0", "F1"] });
  }
});

test("copy options reach only a desktop that advertised them", async (t) => {
  const copy = { turns: 1, crop: null, flip_h: false };
  const options = { format: "webp", removeLocation: true };
  for (const [info, expected] of [
    [{ imageCopyFormats: ["jpg", "png", "webp"], removeLocation: true }, { format: "webp", removeLocation: true }],
    [{ imageCopyFormats: ["jpg", "png"] }, {}],
    [{ removeLocation: true }, { removeLocation: true }],
    [{}, {}],
  ]) {
    const writes = [];
    const { client } = await connect(t, info, { "POST /api/item/image-edit": (body) => { writes.push(body); return { id: "a" }; } });
    await client.saveCopy("a", copy, options);
    assert.equal(writes[0].copy, true);
    assert.equal(writes[0].format, expected.format);
    assert.equal(writes[0].removeLocation, expected.removeLocation);
  }
  // HEIC is not an output format, even when a server lists it.
  const writes = [];
  const { client } = await connect(t, { imageCopyFormats: ["jpg", "heic"] }, { "POST /api/item/image-edit": (body) => { writes.push(body); return { id: "a" }; } });
  await client.saveCopy("a", copy, { format: "heic" });
  assert.equal(writes[0].format, undefined);
});

/* ---- The sheet: progress, failure, partial and undo as the person sees them ---- */

async function sheet(t, store, label = "Mark seen") {
  const { editMatches, changes, undoChange, watchChanges, batchProgress } = await import("../src/ui/batch.ts");
  const dialogs = [];
  setNativeModuleForTests({ choose: async (options) => { const o = JSON.parse(options); dialogs.push(o); return o.title === label + "?" ? label : ""; } });
  t.after(() => setNativeModuleForTests(undefined));
  const messages = [];
  const stop = watchChanges((e) => messages.push(e.message));
  t.after(stop);
  return { editMatches, changes, undoChange, batchProgress, dialogs, messages, run: () => editMatches(store, { scope: "all" }, undefined, label) };
}
const planner = (write) => async (request, onProgress) => {
  if (request.preview) return { count: 300000, changed: 300000 };
  if (!request.action) return { count: 300000 };
  return write(request, onProgress);
};

test("a batch edit shows live progress and ends as Updated N files with Undo", async (t) => {
  const store = {
    serverUrl: "live",
    folders: [],
    updateMatching: planner((request, onProgress) => {
      for (const done of [0, 12000, 12000, 300000]) onProgress(status({ done }));
      return { count: 300000, changed: 300000, changeSetId: "batch-A", status: "complete", total: 300000, done: 300000 };
    }),
  };
  const s = await sheet(t, store);
  await s.run();
  assert.deepEqual(s.messages, [
    "Updating 300,000 files…",
    "Updating 0 of 300,000 files…",
    "Updating 12,000 of 300,000 files…",
    "Updating 300,000 of 300,000 files…",
    "Updated 300,000 files",
  ]);
  assert.equal(s.batchProgress("live"), undefined);
  assert.equal(s.changes("live")[0].id, "batch-A");
  assert.equal(s.changes("live")[0].partial, undefined);
});

test("a batch edit picked in another language runs the same action and its history follows the language", async (t) => {
  const { matchingChoices, matchingLabel, matchingMenu, changeScope } = await import("../src/ui/batch.ts");
  const requests = [];
  const store = {
    serverUrl: "translated",
    folders: [{ id: "F", name: "Art" }],
    updateMatching: planner((request) => {
      requests.push(request);
      return { count: 300000, changed: 300000, changeSetId: "batch-T", status: "complete", total: 300000, done: 300000 };
    }),
  };
  t.after(() => setActiveLocale("en"));
  for (const locale of SUPPORTED_LOCALES) {
    setActiveLocale(locale);
    assert.equal(new Set(matchingMenu().choices).size, matchingChoices.length, locale + " choices stay distinct");
  }
  const original = CATALOGS.de["batch.mark_seen"];
  t.after(() => { CATALOGS.de["batch.mark_seen"] = original; });
  CATALOGS.de["batch.mark_seen"] = "Als gesehen markieren";
  setActiveLocale("de");
  const s = await sheet(t, store);
  setNativeModuleForTests({ choose: async (options) => JSON.parse(options).choices[0] ?? "" });
  await s.editMatches(store, { folderId: "F" }, undefined, "Als gesehen markieren");
  assert.equal(requests[0].action, "seen");
  const [row] = s.changes("translated");
  assert.equal(row.label, "Mark seen");
  assert.equal(matchingLabel(row.label), "Als gesehen markieren");
  setActiveLocale("en");
  assert.equal(matchingLabel(row.label), "Mark seen");
  assert.equal(changeScope(row), "Art");
  assert.equal(changeScope({ ...row, target: { trash: false } }), "All Files");
  assert.equal(changeScope({ ...row, target: undefined, scope: "Older text" }), "Older text");
});

test("a failed batch shows its reason, keeps no Undo and is not remembered", async (t) => {
  const store = {
    serverUrl: "failed",
    folders: [],
    updateMatching: planner(() => ({ count: 300000, changed: 0, changeSetId: "batch-F", status: "failed", total: 300000, done: 100, error: "The disk is full." })),
  };
  const s = await sheet(t, store);
  await s.run();
  assert.equal(s.changes("failed").length, 0);
  assert.deepEqual(s.dialogs.slice(-1)[0].title, "Couldn’t edit files");
  assert.equal(s.dialogs.slice(-1)[0].message, "The disk is full.");
  assert.equal(s.batchProgress("failed"), undefined);
});

test("a partial batch keeps its recovery key and offers Undo again", async (t) => {
  const store = {
    serverUrl: "partial-batch",
    folders: [],
    updateMatching: planner(() => ({ count: 300000, changed: 0, changeSetId: "batch-P", status: "partial", total: 300000, done: 4000, error: "Some rows are locked." })),
  };
  const s = await sheet(t, store);
  await s.run();
  const [row] = s.changes("partial-batch");
  assert.equal(row.id, "batch-P");
  assert.equal(row.partial, true);
  assert.equal(row.changed, 4000);
  assert.equal(s.dialogs.slice(-1)[0].title, "Undo available in Uploads and edits");
  assert.equal(s.dialogs.slice(-1)[0].message, "Some rows are locked.");
});

test("losing contact while a batch runs keeps the change set for Undo", async (t) => {
  const store = {
    serverUrl: "lost-contact",
    folders: [],
    updateMatching: planner((request, onProgress) => {
      onProgress(status({ done: 500 }));
      throw new Error("could not reach the server (offline)");
    }),
  };
  const s = await sheet(t, store);
  await s.run();
  const [row] = s.changes("lost-contact");
  assert.equal(row.id, "batch-A");
  assert.equal(row.partial, undefined);
  assert.equal(row.phase, "checking");
  assert.equal(row.changed, 500);
  assert.match(s.dialogs.slice(-1)[0].message, /keeps going/);
});

test("undo reports progress and the newer edits that were kept", async (t) => {
  const store = {
    serverUrl: "undo-live",
    folders: [],
    updateMatching: planner(() => ({ count: 300000, changed: 300000, changeSetId: "batch-U", status: "complete", total: 300000, done: 300000 })),
    undoBatch: async (key, onProgress) => {
      assert.equal(key, "batch-U");
      onProgress(status({ status: "undoing", total: 300000, done: 25000 }));
      return 7;
    },
  };
  const s = await sheet(t, store);
  await s.run();
  s.messages.length = 0;
  await s.undoChange(store, s.changes("undo-live")[0]);
  assert.deepEqual(s.messages, ["Undoing Mark seen…", "Undoing Mark seen · 25,000 of 300,000 files…", "Undone · 7 newer edits kept"]);
  assert.equal(s.changes("undo-live").length, 0);
});

test("an older desktop keeps the one-step edit message and Undo flow", async (t) => {
  const store = {
    serverUrl: "legacy-sheet",
    folders: [],
    updateMatching: planner(() => ({ count: 300000, changed: 300000, changeSetId: "batch-L" })),
    undoBatch: async () => 0,
  };
  const s = await sheet(t, store);
  await s.run();
  assert.deepEqual(s.messages, ["Updating 300,000 files…", "Updated 300,000 files"]);
  assert.equal(s.changes("legacy-sheet")[0].id, "batch-L");
});

test("uniform edits reach a desktop that advertises batch-update as one call; an older one declines", async (t) => {
  const bodies = [];
  const { client, snap } = await connect(t, { listDeltaVersion: 1, itemBatchUpdate: { version: 1, maxItems: 256 } }, {
    "POST /api/item/batch-update": (body) => {
      bodies.push(body);
      return { requested: 2, updated: 1, results: [{ id: "a", updated: true, modifiedAt: 9 }, { id: "b", status: 404, error: "item b not found" }] };
    },
  });
  assert.equal(snap.stats.itemBatchUpdateMax, 256);
  assert.equal(client.batchUpdateLimit(), 256);
  const results = await client.updateItems(["a", "b"], { addTags: ["x"] });
  assert.deepEqual(bodies, [{ ids: ["a", "b"], update: { addTags: ["x"] } }]);
  assert.deepEqual(results, [{ id: "a", ok: true, updated: true, modifiedAt: 9 }, { id: "b", ok: false, status: 404, error: "item b not found" }]);
  assert.equal(await client.updateItems(["a", "b"], { imageEdit: { turns: 1 } }), null);
  assert.equal(await client.updateItems(Array.from({ length: 257 }, (_, i) => String(i)), { seen: true }), null);
  // A daemon that lost the route since it advertised it: single updates from now on.
  const gone = await connect(t, { itemBatchUpdate: { version: 1, maxItems: 256 } }, {});
  assert.equal(await gone.client.updateItems(["a", "b"], { seen: true }), null);
  assert.equal(gone.client.batchUpdateLimit(), 0);
  // Without list deltas the phone merges each item's lists itself.
  const legacy = await connect(t, { itemBatchUpdate: { version: 1, maxItems: 256 } }, {});
  assert.equal(await legacy.client.updateItems(["a", "b"], { removeTags: ["x"] }), null);
  assert.equal(legacy.calls.length, 0);
});
