import assert from "node:assert/strict";
import test from "node:test";
import { createFolderPager } from "../src/ui/folderPager.ts";
import { folderIndex, childFoldersOf, folderSubtreeIds } from "../src/ui/logic.ts";
import { level } from "../src/ui/directory.ts";
import { PhoenixClient } from "../src/ui/api.ts";
import { createTextMirror } from "../src/ui/textMirror.ts";

test("typing faster than React commits never rolls back a native edit or caret", () => {
  const mirror = createTextMirror();
  const writes = [];
  const field = { text: "日本語", setText(value) { this.text = value; writes.push(value); } };
  for (const value of ["日", "日本", "日本語"]) mirror.edited(value);
  mirror.committed("日", field);
  mirror.committed("日本語", field);
  assert.deepEqual(writes, []);
  mirror.committed("", field);
  mirror.committed("tag:example", field);
  assert.deepEqual(writes, ["", "tag:example"]);
});

const row = id => ({ id, name: id });
const result = (ids, hasMore = false, fromIndex = false) => ({ items: ids.map(row), hasMore, fromIndex });
const ids = pager => pager.snapshot().items.map(i => i.id);
const tick = () => new Promise(resolve => setImmediate(resolve));
const requests = () => {
  const calls = [];
  return { calls, fetch: offset => new Promise((resolve, reject) => calls.push({ offset, resolve, reject })) };
};

test("opening a sibling has its own first frame, and a late page cannot leak into it", async () => {
  const queue = requests();
  const a = createFolderPager([row("a")], queue.fetch);
  const stop = a.start();
  assert.deepEqual(ids(a), ["a"]);
  const b = createFolderPager([row("b")], queue.fetch);
  stop();
  b.start();
  queue.calls[1].resolve(result(["b", "c"]));
  queue.calls[0].resolve(result(["stale"]));
  await tick();
  assert.deepEqual(ids(a), ["a"]);
  assert.deepEqual(ids(b), ["b", "c"]);
  assert.equal(b.snapshot().loading, false);
});

test("reconnect keeps cached rows, supersedes the offline request and retries without losing position", async () => {
  const queue = requests();
  const pager = createFolderPager([row("seed")], queue.fetch);
  const events = [];
  const unsubscribe = pager.subscribe(() => events.push(ids(pager)));
  const stop = pager.start();
  pager.reconnect();
  await pager.load();
  assert.deepEqual(queue.calls.map(r => r.offset), [0, 0]);
  queue.calls[0].resolve(result(["wrong"], true, true));
  await tick();
  assert.deepEqual(ids(pager), ["seed"]);
  queue.calls[1].resolve(result(["1", "2"], true));
  await tick();
  const failure = pager.load();
  queue.calls[2].reject(new Error("lost connection"));
  await failure;
  assert.equal(pager.snapshot().failed, true);
  assert.deepEqual(ids(pager), ["1", "2"]);
  const retry = pager.load();
  queue.calls[3].resolve(result(["2", "3"], true));
  await retry;
  assert.deepEqual(ids(pager), ["1", "2", "3"]);
  const last = pager.load();
  queue.calls[4].resolve(result([], true));
  await last;
  assert.equal(pager.snapshot().hasMore, false);
  assert.deepEqual(queue.calls.map(r => r.offset), [0, 0, 2, 2, 4]);
  assert.ok(events.every(rows => rows.length));
  unsubscribe();
  stop();
});

test("a 55,000-folder tree is indexed once, keeps orphans visible and isolates new snapshots", () => {
  const tree = Array.from({ length: 55000 }, (_, i) => ({ id: String(i), name: "Folder " + i, parentId: i ? String(Math.floor((i-1)/10)) : null }));
  tree[54999].parentId = "absent";
  const index = folderIndex(tree);
  assert.equal(folderIndex(tree), index);
  assert.deepEqual(childFoldersOf(tree, "0").map(f => +f.id), [1,2,3,4,5,6,7,8,9,10]);
  assert.deepEqual(level(tree, null, "", "Name", new Map()).map(f => f.id), ["0","54999"]);
  assert.equal(folderSubtreeIds(tree,"0").size, 54999);
  assert.notEqual(folderIndex(tree.slice()), index);
});

test("an authenticated first page reaches the browser while the directory is still downloading", async t => {
  const client = new PhoenixClient("http://localhost:47120", "sample");
  const directory = Promise.withResolvers();
  const seen = [];
  t.mock.method(globalThis, "fetch", async url => {
    switch (new URL(url).pathname) {
      case "/health": return Response.json({ ok:true });
      case "/api/item/list": return Response.json({ status:"success", data:[{id:"fast"}] });
      default: return directory.promise;
    }
  });
  const snapshot = client.snapshot(5, items => seen.push(...items.map(item => item.id)));
  await tick();
  assert.deepEqual(seen, ["fast"]);
  directory.resolve(Response.json({ status:"success", data:{ mobileDirectory:true, folders:[] } }));
  assert.equal((await snapshot).items[0].id, "fast");
  assert.deepEqual(seen, ["fast"]);
});

test("a late item response after an unauthorized snapshot never calls back", async t => {
  const client = new PhoenixClient("http://localhost:47120", "sample");
  const page = Promise.withResolvers();
  const seen = [];
  t.mock.method(globalThis, "fetch", async url => {
    switch (new URL(url).pathname) {
      case "/health": return Response.json({ ok:true });
      case "/api/item/list": return page.promise;
      default: return new Response(null,{ status:401 });
    }
  });
  await assert.rejects(client.snapshot(5, () => seen.push(true)));
  page.resolve(Response.json({ status:"success", data:[{id:"late"}] }));
  await tick();
  assert.deepEqual(seen, []);
});
