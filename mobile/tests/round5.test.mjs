import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { CATALOG_FORMAT, updateCatalog } from "../src/ui/catalog.ts";
import { DEMO_ITEMS } from "../src/ui/demo.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { smartFolder } from "../src/ui/refine.ts";
import { nativeCatalog } from "./native-catalog.mjs";

test("4,096 ratings, Trash and Undo each commit the queue and project IDs just once", (t) => {
  const records = new Map();
  let writes = 0,
    projections = 0;
  const kv = {
    getString: (k) => records.get(k),
    set: (k, v) => {
      if (k.endsWith("/queue")) writes++;
      records.set(k, v);
    },
    remove: (k) => records.delete(k),
  };
  const lib = new OfflineLibrary("bulk", kv);
  lib.updateIndex = (ids) => {
    assert.equal(ids.length, 4096);
    projections++;
  };
  const ids = Array.from({ length: 4096 }, (_, i) => String(i));
  for (const update of [{ star: 4 }, { trash: true }, { trash: false }]) {
    const edits = ids.map((id) => ({ id, update }));
    const start = process.cpuUsage();
    lib.enqueueEdits(edits);
    t.diagnostic(JSON.stringify(update) + " " + (process.cpuUsage(start).user / 1000).toFixed(2) + " ms CPU");
  }
  assert.equal(writes, 3);
  assert.equal(projections, 3);
  const cold = new OfflineLibrary("bulk", kv).queue;
  assert.equal(cold.length, 3 * 4096);
  assert.equal(new Set(cold.map((e) => e.key)).size, cold.length);
  assert.deepEqual(
    cold.filter((e) => e.id === "4089").map((e) => e.update),
    [{ star: 4 }, { trash: true }, { trash: false }],
  );
});

test("low space only gates rebuilds of an older layout, including when notes contain SQL text", async (t) => {
  let low = false,
    attempts = 0;
  const native = nativeCatalog(t);
  native.fail = (plan, rebuild) => {
    assert.ok(!plan.some(([sql]) => sql === "DELETE FROM media"));
    if (rebuild) {
      attempts++;
      if (low) throw Error("low space");
    }
  };
  const lib = new OfflineLibrary("low-space");
  assert.equal(await lib.indexed, true);
  low = true;
  lib.upsert([{ ...DEMO_ITEMS[0], annotation: "DELETE FROM revision" }]);
  assert.equal(await lib.indexed, true);
  lib.upsert([], ["missing"]);
  assert.equal(await lib.indexed, true);
  assert.equal(await lib.rebuild(), true, "a current layout reopens in place");
  assert.equal(attempts, 0);
  // The layout probe now sees an older format, which must be dropped first.
  native.db("low-space").exec("DELETE FROM format; INSERT INTO format VALUES(" + (CATALOG_FORMAT - 1) + ")");
  assert.equal(await lib.rebuild(), false);
  assert.equal(attempts, 1);
  const swift = readFileSync(new URL("../Modules/SuzakuNative/ios/Catalog.swift", import.meta.url), "utf8");
  assert.match(swift, /if rebuild,\s+let available/);
  assert.doesNotMatch(swift, /request.contains/);
});

test("a malformed cached body doesn't interrupt projection or admit invalid rating predicates", () => {
  const rows = updateCatalog([
    ["bad", { ...DEMO_ITEMS[0], tags: undefined }],
    ["good", DEMO_ITEMS[1]],
  ]);
  assert.deepEqual(
    rows[1][1].map((r) => r[0]),
    ["good"],
  );
  for (const min_rating of [6, -1, 1.5, "4 is:fav"])
    assert.equal(smartFolder({ id: "1", name: "x", min_rating }), undefined);
});

import { displayCrop, sourceCrop, dragCrop, readEdit, UNIT } from "../src/ui/imageEdit.ts";
test("moving each crop handle round-trips all rotations and flips in source space", () => {
  for (const turns of [0, 1, 2, 3])
    for (const flip_h of [true, false]) {
      const edit = { turns, flip_h, crop: { x: 1200, y: 3000, w: 24000, h: 47000 } };
      const screen = displayCrop(edit);
      assert.deepEqual(sourceCrop(edit, screen), edit.crop);
      for (const h of ["move", "nw", "ne", "sw", "se"])
        for (const d of [-UNIT, UNIT, 200]) {
          const changed = dragCrop(screen, h, d, -d);
          const next = { ...edit, crop: sourceCrop(edit, changed) };
          assert.ok(readEdit(next));
          assert.deepEqual(displayCrop(next), changed);
        }
    }
});

import { intent } from "../src/ui/listDelta.ts";
import { applyItemUpdate } from "../src/ui/offline.ts";
test("list deltas survive cold replay and retain concurrent desktop additions and removals", () => {
  const before = { ...DEMO_ITEMS[0], tags: ["Alpha", "beta"], folders: ["A", "B"] };
  const lib = new OfflineLibrary("edits");
  lib.enqueueEdit(before.id, intent(before, { tags: ["Alpha", "blue"], folders: ["A", "C"] }));
  const patch = new OfflineLibrary("edits").queue[0].update;
  assert.deepEqual(patch, { addTags: ["blue"], removeTags: ["beta"], addFolders: ["C"], removeFolders: ["B"] });
  const current = { ...before, tags: ["beta", "green", "BLUE"], folders: ["B", "D"] };
  const result = applyItemUpdate(current, patch);
  assert.deepEqual(result.tags, ["green", "BLUE"]);
  assert.deepEqual(result.folders, ["D", "C"]);
  assert.deepEqual(applyItemUpdate(result, patch), result);
});

test("a partial rollback retains a recovery key until Undo succeeds", async (t) => {
  const { editMatches, changes, undoChange } = await import("../src/ui/batch.ts");
  const { setNativeModuleForTests } = await import("../src/ui/nativeBridge.ts");
  setNativeModuleForTests({ choose: async () => "Mark seen" });
  t.after(() => setNativeModuleForTests(undefined));
  let retry = false;
  const store = {
    serverUrl: "partial",
    updateMatching: async (request) => {
      if (request.expected)
        throw Error("The edit stopped after 15 of 30 files. Undo change set batch-ABC to restore them.");
      return { count: 30, changed: 30 };
    },
    undoBatch: async (key) => {
      assert.equal(key, "batch-ABC");
      if (!retry) throw Error("Still running");
      return 2;
    },
  };
  await editMatches(store, { scope: "all" }, undefined, "Mark seen");
  const [row] = changes("partial");
  assert.ok(row.partial);
  assert.equal(row.changed, 15);
  await undoChange(store, row);
  assert.equal(changes("partial").length, 1);
  retry = true;
  await undoChange(store, row);
  assert.equal(changes("partial").length, 0);
});

import { PhoenixClient, NetworkError } from "../src/ui/api.ts";
test("paired replay uses the advertised list contract and merges fresh lists on older servers", async (t) => {
  const original = globalThis.fetch;
  t.after(() => {
    globalThis.fetch = original;
  });
  for (const supported of [true, false]) {
    const client = new PhoenixClient("http://127.0.0.1:18888", "");
    const writes = [];
    let reads = 0;
    globalThis.fetch = async (url, options) => {
      const path = new URL(url).pathname;
      const ok = (data) => Response.json({ status: "success", data });
      if (path === "/health") return Response.json({ ok: true });
      if (path === "/api/library/info")
        return ok({
          mobileDirectory: true,
          folders: [],
          mobileSearchVersion: 2,
          listDeltaVersion: supported ? 1 : undefined,
          imageCopyFormats: ["png", "webp", "jpg", "heic", "raw"],
          removeLocation: true,
        });
      if (path === "/api/item/list") return ok([]);
      if (path === "/api/item/info") {
        reads++;
        return ok({ id: "a", tags: ["desktop"], folders: ["host"] });
      }
      writes.push(JSON.parse(options.body));
      return ok({ id: "a" });
    };
    const snap = await client.snapshot(5);
    assert.deepEqual(snap.stats.imageCopyFormats, ["png", "webp", "jpg"]);
    const patch = { addTags: ["phone"], addFolders: ["local"] };
    await client.updateItem("a", patch);
    assert.equal(reads, supported ? 0 : 1);
    assert.deepEqual(
      writes[0],
      supported ? { id: "a", ...patch } : { id: "a", tags: ["desktop", "phone"], folders: ["host", "local"] },
    );
    await client.saveCopy(
      "a",
      { turns: 1, crop: null, flip_h: false },
      { format: "webp", removeLocation: true },
    );
    assert.equal(writes[1].removeLocation, true);
    assert.equal(writes[1].format, "webp");
    setNativeModuleForTests({ uploadFile: async () => JSON.stringify({ status: 409, body: "" }) });
    t.after(() => setNativeModuleForTests(undefined));
    await assert.rejects(
      client.uploadItem({
        transferPath: "uploads/12345678-1234-1234-abcd-123456789abc.transfer",
        filename: "movie.mp4",
        mimeType: "video/mp4",
      }),
      NetworkError,
    );
  }
});
