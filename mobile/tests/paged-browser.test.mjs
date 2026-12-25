// Paged collection browsers (All Tags, Duplicates): error/retry states, stale-request guards,
// delayed loading indicator, and plain-language copy.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import { PagedController, snapshotForSource, loadingSnapshot } from "../src/ui/collections/pagedBrowser.ts";
import {
  DUPLICATES_COPY,
  TAGS_COPY,
  duplicateClusterTitle,
  duplicateGroupCountLabel,
  tagCountLabel,
} from "../src/ui/collections/browserCopy.ts";

function deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}
const tick = () => new Promise((r) => setImmediate(r));
const page = (names, nextCursor = null) => ({ items: names.map((name) => ({ name })), nextCursor });
const names = (c) => c.getSnapshot().items.map((i) => i.name);

function make(fetcher, extra = {}) {
  const c = new PagedController({ keyOf: (i) => i.name, errorText: "Couldn't load.", ...extra });
  c.setFetcher(fetcher);
  return c;
}

test("starts in a loading state, never an implicit empty state", () => {
  const c = make(() => new Promise(() => {}));
  assert.equal(c.getSnapshot().loading, true);
  assert.equal(c.getSnapshot().error, null);
  assert.deepEqual(c.getSnapshot().items, []);
});

test("a rejected first load surfaces plain error copy (not the raw error) and Retry repeats it", async () => {
  let calls = 0;
  const c = make(async () => {
    calls += 1;
    if (calls === 1) throw new Error("SQLITE_IOERR: disk I/O error at 0x7f");
    return page(["a", "b"]);
  });
  c.reset();
  await tick();
  assert.equal(c.getSnapshot().error, "Couldn't load.");
  assert.equal(c.getSnapshot().loading, false);
  assert.deepEqual(c.getSnapshot().items, []);

  c.retry();
  assert.equal(c.getSnapshot().loading, true);
  assert.equal(c.getSnapshot().error, null);
  await tick();
  assert.deepEqual(names(c), ["a", "b"]);
  assert.equal(c.getSnapshot().error, null);
});

test("a failed append keeps loaded rows and Retry repeats the same cursor", async () => {
  const cursors = [];
  let failNext = false;
  const c = make(async (cursor) => {
    cursors.push(cursor);
    if (cursor === null) return page(["a"], "c1");
    if (failNext) { failNext = false; throw new Error("boom"); }
    return page(["b"], null);
  });
  c.reset();
  await tick();
  failNext = true;
  c.loadMore();
  await tick();
  assert.equal(c.getSnapshot().error, "Couldn't load.");
  assert.deepEqual(names(c), ["a"]);
  assert.equal(c.getSnapshot().nextCursor, "c1");

  c.retry();
  await tick();
  assert.deepEqual(cursors, [null, "c1", "c1"]);
  assert.deepEqual(names(c), ["a", "b"]);
  assert.equal(c.getSnapshot().error, null);
});

test("a failed refresh keeps the old rows and flags the error", async () => {
  let fail = false;
  const c = make(async () => { if (fail) throw new Error("x"); return page(["a"]); });
  c.reset();
  await tick();
  fail = true;
  c.refresh();
  await tick();
  assert.deepEqual(names(c), ["a"]);
  assert.equal(c.getSnapshot().error, "Couldn't load.");
});

test("append dedupes by key", async () => {
  const c = make(async (cursor) => (cursor === null ? page(["a", "b"], "n") : page(["b", "c"])));
  c.reset();
  await tick();
  c.loadMore();
  await tick();
  assert.deepEqual(names(c), ["a", "b", "c"]);
});

test("loadMore is ignored while loading, when exhausted, and after an error", async () => {
  // While loading.
  let calls = 0;
  const d = deferred();
  const c = make(() => { calls += 1; return d.promise; });
  c.reset();
  c.loadMore();
  assert.equal(calls, 1);
  // Exhausted (nextCursor === null).
  d.resolve(page(["a"], null));
  await tick();
  c.loadMore();
  assert.equal(calls, 1);

  // After an error, even with a non-null nextCursor: Retry is the only way forward.
  let fail = false;
  let calls2 = 0;
  const e = make(async (cursor) => {
    calls2 += 1;
    if (cursor === null) return page(["a"], "c1");
    if (fail) throw new Error("boom");
    return page(["b"]);
  });
  e.reset();
  await tick();
  fail = true;
  e.loadMore();
  await tick();
  assert.equal(e.getSnapshot().error, "Couldn't load.");
  assert.equal(e.getSnapshot().nextCursor, "c1");
  const before = calls2;
  e.loadMore();
  await tick();
  assert.equal(calls2, before);
});

test("double-tapping Retry after a failed append keeps one request and never resets to page 1", async () => {
  const cursors = [];
  let fail = true;
  const d = deferred();
  const c = make(async (cursor) => {
    cursors.push(cursor);
    if (cursor === null) return page(["a"], "c1");
    if (fail) { fail = false; throw new Error("boom"); }
    return d.promise;
  });
  c.reset();
  await tick();
  c.loadMore();
  await tick();
  assert.equal(c.getSnapshot().error, "Couldn't load.");

  c.retry();
  c.retry(); // second tap while the first retry is in flight
  assert.deepEqual(cursors, [null, "c1", "c1"]);
  assert.deepEqual(names(c), ["a"]);
  d.resolve(page(["b"]));
  await tick();
  assert.deepEqual(names(c), ["a", "b"]);
});

test("double-tapping Retry on a first-page error fires a single request", async () => {
  let calls = 0;
  const d = deferred();
  const c = make(() => { calls += 1; if (calls === 1) throw new Error("x"); return d.promise; });
  c.reset();
  await tick();
  c.retry();
  c.retry();
  assert.equal(calls, 2);
});

test("reset never publishes a cleared-but-not-loading snapshot", async () => {
  const c = make(async () => page(["a"]));
  c.reset();
  await tick();
  const seen = [];
  c.subscribe((s) => seen.push(s));
  c.reset();
  assert.equal(seen.length, 1);
  assert.deepEqual(seen[0].items, []);
  assert.equal(seen[0].loading, true);
  assert.equal(seen[0].error, null);
});

test("refresh with rows on screen never arms the loading indicator", async (t) => {
  const d = deferred();
  let first = true;
  const c = make(() => { if (first) { first = false; return Promise.resolve(page(["a"])); } return d.promise; }, { spinnerDelayMs: 250 });
  c.reset();
  await tick();
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const seen = [];
  c.subscribe((s) => seen.push(s.showLoading));
  c.refresh();
  t.mock.timers.tick(1000);
  assert.equal(seen.includes(true), false);
  assert.deepEqual(names(c), ["a"]);
});

test("snapshotForSource hides the previous source's empty/error state until reset commits", () => {
  const emptyDone = { items: [], nextCursor: null, loading: false, showLoading: false, error: null };
  const errored = { ...emptyDone, error: "Couldn't load." };
  // Query cleared from an unmatched search: controller still holds the old empty snapshot.
  assert.deepEqual(snapshotForSource(emptyDone, "zzz", ""), loadingSnapshot());
  assert.deepEqual(snapshotForSource(errored, "server-a", "server-b"), loadingSnapshot());
  assert.equal(snapshotForSource(emptyDone, "", ""), emptyDone);
  // Before the first reset ever ran.
  assert.equal(snapshotForSource(emptyDone, null, "x").loading, true);
});

test("a stale slow response cannot overwrite a newer source", async () => {
  const slow = deferred();
  const fast = deferred();
  const queue = [slow, fast];
  const c = make(() => queue.shift().promise);
  c.reset(); // request A (slow)
  c.cancel();
  c.reset(); // request B (fast)
  fast.resolve(page(["new"]));
  await tick();
  slow.resolve(page(["stale"]));
  await tick();
  assert.deepEqual(names(c), ["new"]);
  assert.equal(c.getSnapshot().loading, false);
});

test("a stale rejection cannot raise an error or clear loading for a newer request", async () => {
  const slow = deferred();
  const next = deferred();
  const queue = [slow, next];
  const c = make(() => queue.shift().promise);
  c.reset();
  c.reset();
  slow.reject(new Error("old"));
  await tick();
  assert.equal(c.getSnapshot().error, null);
  assert.equal(c.getSnapshot().loading, true);
  next.resolve(page(["ok"]));
  await tick();
  assert.deepEqual(names(c), ["ok"]);
});

test("cancel() invalidates the in-flight request", async () => {
  const d = deferred();
  const c = make(() => d.promise);
  c.reset();
  c.cancel();
  d.resolve(page(["late"]));
  await tick();
  assert.deepEqual(names(c), []);
});

test("reset clears stale rows immediately; refresh keeps them", async () => {
  const d = deferred();
  let first = true;
  const c = make(() => { if (first) { first = false; return Promise.resolve(page(["a"])); } return d.promise; });
  c.reset();
  await tick();
  c.refresh();
  assert.deepEqual(names(c), ["a"]);
  assert.equal(c.getSnapshot().loading, true);
  c.reset();
  assert.deepEqual(names(c), []);
  assert.equal(c.getSnapshot().loading, true);
});

test("loading indicator is delayed: hidden for fast loads, shown for slow ones", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const d = deferred();
  const c = make(() => d.promise, { spinnerDelayMs: 250 });
  c.reset();
  assert.equal(c.getSnapshot().loading, true);
  assert.equal(c.getSnapshot().showLoading, false);
  t.mock.timers.tick(249);
  assert.equal(c.getSnapshot().showLoading, false);
  t.mock.timers.tick(1);
  assert.equal(c.getSnapshot().showLoading, true);
});

test("a fast load never shows the indicator", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const seen = [];
  const c = make(async () => page(["a"]), { spinnerDelayMs: 250 });
  c.subscribe((s) => seen.push(s.showLoading));
  c.reset();
  await tick();
  t.mock.timers.tick(1000);
  assert.equal(seen.includes(true), false);
  assert.equal(c.getSnapshot().loading, false);
});

test("debounced reset reports loading (no empty-state flash) and fires once after the delay", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let calls = 0;
  const c = make(async () => { calls += 1; return page(["a"]); });
  c.reset(120);
  c.cancel();
  c.reset(120);
  assert.equal(c.getSnapshot().loading, true);
  assert.deepEqual(names(c), []);
  t.mock.timers.tick(119);
  assert.equal(calls, 0);
  t.mock.timers.tick(1);
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(calls, 1);
});

test("a synchronously throwing fetcher is reported as an error", async () => {
  const c = make(() => { throw new Error("sync"); });
  c.reset();
  await tick();
  assert.equal(c.getSnapshot().error, "Couldn't load.");
  assert.equal(c.getSnapshot().loading, false);
});

test("browser copy is plain language: no BLAKE3 / digest / hash jargon", () => {
  const strings = [
    ...Object.values(TAGS_COPY),
    ...Object.values(DUPLICATES_COPY),
    tagCountLabel(0, false, "0"),
    tagCountLabel(1, true, "1"),
    duplicateGroupCountLabel(1, "1"),
    duplicateGroupCountLabel(3, "3"),
    duplicateClusterTitle("2"),
  ];
  for (const text of strings) assert.doesNotMatch(text, /blake3|digest|hash|sha/i, text);
  assert.equal(duplicateClusterTitle("2"), "2 identical copies");
  assert.equal(duplicateGroupCountLabel(1, "1"), "1 set of identical files");
  assert.equal(tagCountLabel(2, true, "2"), "2+ tags");
});

test("both screens render copy from the shared module and render no user-facing hash jargon", () => {
  for (const file of ["DuplicatesScreen.tsx", "TagsBrowser.tsx"]) {
    const src = readFileSync(new URL(`../src/ui/screens/${file}`, import.meta.url), "utf8");
    assert.match(src, /usePagedBrowser/, file);
    assert.doesNotMatch(src, /reqGen|failedRequestRef/, `${file} still hand-rolls paging`);
    // String/template literals and JSX text only; identifiers like cluster.digest are fine.
    const literals = [
      ...[...src.matchAll(/(["'`])((?:\\.|(?!\1).)*)\1/g)].map((m) => m[2]),
      ...[...src.matchAll(/>([^<>{}=]+)</g)].map((m) => m[1]),
    ];
    for (const text of literals) assert.doesNotMatch(text, /blake3|raw digest/i, `${file}: ${text}`);
  }
});
