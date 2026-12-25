import assert from "node:assert/strict";
import test from "node:test";
import { OfflineLibrary, MAX_RESULT_ITEMS } from "../src/ui/offline.ts";
import { normalizeItem, SuzakuApiError } from "../src/ui/protocol.ts";

function storage() {
  const map = new Map(), reads = [];
  return { reads, getString: key => { reads.push(key); return map.get(key); },
    set: (key, value) => map.set(key, value), remove: key => map.delete(key) };
}
const row = (id, patch = {}) => normalizeItem({ id, name: id, ...patch });

test("one mark-seen survives replay without rereading the folder tree or any unrelated rows", async () => {
  const kv = storage(), url = "https://example.test";
  const seed = new OfflineLibrary(url, kv);
  const rows = Array.from({ length: MAX_RESULT_ITEMS }, (_, n) => row(String(n)));
  seed.setFolders(Array.from({ length: 55000 }, (_, n) => ({ id: String(n), name: "F" + n })));
  seed.setFrontPage(rows.slice(0, 120));
  seed.upsert(rows.slice(120));
  const index = new OfflineLibrary(url, kv);
  const tree = index.folders;
  assert.equal(tree.length, 55000);
  kv.reads.length = 0;
  assert.equal(index.setFolders(tree.map(folder => ({ ...folder }))), tree);
  assert.equal(index.snapshot().folders, tree);
  assert.equal(kv.reads.filter(k => k.includes("/folders")).length, 0);
  kv.reads.length = 0;
  index.enqueueEdit("9", { seen: true });
  let next, calls = 0;
  const client = { updateItem: async id => row(id, { seen: true, star: 3 }) };
  const update = (changed, added) => { calls++; next = index.reconcileWindow(rows, changed, added); };
  await Promise.all([index.flush(client, () => true, update), index.flush(client, () => true, update)]);
  assert.equal(calls, 1);
  assert.equal(next[9].seen, true);
  assert.equal(next[9].star, 3);
  assert.equal(next.filter((item, i) => item !== rows[i]).length, 1);
  assert.equal(kv.reads.filter(k => k.includes("/folders") || k.includes("/item/") && !k.endsWith("/9")).length, 0);
  const changed = tree.with(54999, { ...tree[54999], coverItemId: "new", unseenCount: 2 });
  assert.equal(index.setFolders(changed), changed);
  assert.equal(new OfflineLibrary(url, kv).folders.at(-1).coverItemId, "new");
  index.setFolders([]);
  assert.deepEqual(index.folders, []);
});

test("durable checkpoints restore rejected trash, overlay new edits and introduce upload receipts", async () => {
  const index = new OfflineLibrary("desktop", storage());
  const a = row("a"), b = row("b"), c = row("c", { isDeleted: true });
  index.setFrontPage([a, b, c]);
  index.enqueueEdit("a", { trash: true });
  index.enqueueEdit("c", { trash: false });
  assert.equal(index.projectedItem("a"), undefined);
  assert.equal(index.projectedItem("c").trashed, false);
  await index.enqueueUpload({ filename: "file.jpg", dataBase64: "YWJj", mimeType: "image/jpeg" });
  let window = [b, index.projectedItem("c")];
  await index.flush({
    updateItem: async () => { throw new SuzakuApiError("denied", 400); },
    uploadItem: async () => row("new"),
  }, () => true, (changed, entering) => {
    window = index.reconcileWindow(window, changed, entering);
  });
  assert.deepEqual(window.map(i => i.id), ["new", "a", "b"]);
  assert.equal(window[2], b);
  assert.equal(index.queue.length, 2);
  index.enqueueEdit("b", { star: 4 });
  assert.equal(index.reconcileWindow(window, new Set(["b"]), new Set())[2].star, 4);
  assert.equal(index.reconcileWindow(window, new Set(["outside"]), new Set()), window);
});

test("a displayed row retains identity until an authoritative write or a tombstone", () => {
  const index = new OfflineLibrary("desktop", storage());
  index.upsert([row("a"), row("b")]);
  const first = index.projectedItem("a");
  index.upsert([row("b", { seen: true })]);
  assert.equal(index.projectedItem("a"), first);
  index.upsert([row("a", { name: "changed" })]);
  assert.equal(index.projectedItem("a").name, "changed");
  index.upsert([], ["a"]);
  assert.equal(index.projectedItem("a"), undefined);
});
