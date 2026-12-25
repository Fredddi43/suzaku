import { DatabaseSync } from "node:sqlite";
import { nativeCatalog } from "./native-catalog.mjs";
import assert from "node:assert/strict";
import test from "node:test";
import { selectCatalog, schema, updateCatalog } from "../src/ui/catalog.ts";
import { browseItems } from "../src/ui/logic.ts";
import { normalizeItem, normalizeFolders, normalizeLibraryInfo } from "../src/ui/protocol.ts";
import { compileSearch, readSearches } from "../src/ui/search.ts";
import { smartFolder, windowOf } from "../src/ui/refine.ts";
import { actionPlan, templates } from "../src/ui/actions.ts";
import { cancelEdit, resetDraft, identity, cropTo, rotate, readEdit, geometry } from "../src/ui/imageEdit.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { PhoenixClient } from "../src/ui/api.ts";

const now = new Date(2026, 11, 12, 9).getTime();
const digest = "A".repeat(64);
const folders = normalizeFolders([
  { id: "root", numericId: 0, name: "Library" },
  { id: "a", numericId: 7, parentId: "root", name: "Art", description: "水彩" },
]);
const items = [
  normalizeItem({
    id: "a",
    name: "Fox 1",
    tags: ["Forest", "Red"],
    annotation: "Japanese ink",
    url: "https://example.org",
    folders: ["a"],
    star: 4,
    width: 20,
    height: 10,
    ext: "png",
    size: 123,
    modifiedAt: now,
    createdAt: now,
    blake3: digest,
  }),
  normalizeItem({
    id: "b",
    name: "Ink",
    tags: ["Blue"],
    annotation: "Fox",
    ext: "mp4",
    width: 10,
    height: 15,
    star: 0,
    size: 500,
    durationMs: 7777,
    modifiedAt: now - 10 * 86400000,
    createdAt: now - 10 * 86400000,
    blake3: digest,
  }),
];
test("advanced filters agree across SQLite and JS and bind every input", (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  for (const [sql, rows = [[]]] of [...schema, ...updateCatalog(items.map((i) => [i.id, i]))]) {
    const stmt = db.prepare(sql);
    for (const row of rows) stmt.run(...row);
  }
  for (const [query, extra, expected] of [
    ["fox", { scope: { name: true } }, "a"],
    ["fox", { scope: { notes: true } }, "b"],
    ["red", { scope: { tags: true } }, "a"],
    ["水彩", { scope: { folder_description: true } }, "a"],
    ["art", { scope: { folder_name: true } }, "a"],
    [".mp4", { scope: { extension: true } }, "b"],
    ["", { rating_set: 1 }, "b"],
    ["", { rating_set: 17 }, "ab"],
    ["", { folders: [0] }, "a"],
    ["", { width: { min: 20 }, height: { max: 10 }, ratio: { min: 1.8 } }, "a"],
    ["", { duration_ms: { max: 7777 } }, "b"],
    ["", { size_bytes: { min: 124 }, has_note: true, has_url: false }, "b"],
    ["", { modified: { preset: "Last7Days" }, added: { preset: "Today" } }, "a"],
    ["", { note_text: "Ink", url_text: "EXAMPLE" }, "a"],
    ["", { url_text: "' OR 1=1 --" }, ""],
    ["", { omit: "b", digest }, "a"],
  ]) {
    const { options } = compileSearch(query, folders, now, extra);
    const [sql, [args]] = selectCatalog(options, 20);
    assert.equal(sql.includes("OR 1=1"), false);
    assert.equal(
      db
        .prepare(sql)
        .all(...args)
        .map((row) => row.id)
        .join(""),
      expected,
      JSON.stringify(extra),
    );
    assert.equal(
      browseItems(items, options)
        .map((i) => i.id)
        .join(""),
      expected,
      JSON.stringify(extra),
    );
  }
});
test("relative dates follow local calendar days and custom end is exclusive", () => {
  assert.deepEqual(windowOf({ preset: "Yesterday" }, now), [
    new Date(2026, 11, 11).getTime(),
    new Date(2026, 11, 12).getTime(),
  ]);
  assert.deepEqual(windowOf({ preset: "Custom", from_ms: 1, to_ms: 2 }, now), [1, 2]);
});
test("desktop Smart Folders keep inclusion, exclusion, Any, untagged and numeric folder refs", () => {
  const raw = {
    id: "s",
    name: "Art",
    tags: ["Red", "Warm light"],
    excluded_tags: ["ink"],
    tags_any: true,
    tag_untagged: true,
    extra: { folders: [0], rating_set: 16 },
  };
  const saved = smartFolder(raw);
  assert.equal(saved.any, true);
  const c = compileSearch(saved.query, folders, now, saved.extra).options.constraints;
  assert.deepEqual(c.include, ["red", "warm light"]);
  assert.deepEqual(c.exclude, ["ink"]);
  assert.equal(c.untagged, true);
  assert.deepEqual([...c.refine.subtree], ["root", "a"]);
  assert.deepEqual(readSearches(JSON.stringify([saved])), [JSON.parse(JSON.stringify(saved))]);
  assert.equal(smartFolder({ ...raw, oklab_bins: [4] }), undefined);
});
test("ActionDef applies ordered steps once and refuses unsupported or stale steps as a unit", () => {
  const steps = [
    { type: "remove_tags", tags: ["RED"] },
    { type: "add_tags", tags: ["forest", "Blue"] },
    { type: "set_rating", rating: 5 },
    { type: "set_annotation", text: "OK" },
    { type: "move_to_folder", folder: { name: "Library", id: 0 } },
  ];
  const plan = actionPlan({ name: "Review", steps }, folders);
  assert.deepEqual(plan.patch(items[0]), {
    tags: ["Forest", "Blue"],
    star: 5,
    annotation: "OK",
    folders: ["root"],
  });
  for (const bad of [
    { type: "run_plugin" },
    { type: "set_rating", rating: 6 },
    { type: "move_to_folder", folder: { name: "Reused", id: 0 } },
  ]) {
    assert.equal(actionPlan({ name: "Review", steps: [...steps, bad] }, folders), undefined);
  }
  assert.deepEqual(actionPlan(templates[0], folders).patch(items[0]), { favourite: true, star: 5 });
});
test("crop stays in source units, rotates after cropping and respects display flip", () => {
  const turned = rotate({ ...identity, flip_h: true });
  assert.equal(turned.turns, 3);
  const edit = cropTo(turned, 400, 200, 1);
  assert.deepEqual(edit.crop, { x: 16384, y: 0, w: 32768, h: 65536 });
  const g = geometry(edit, 400, 200, 300, 100, true);
  assert.equal(g.left, -50);
  assert.equal(g.w, 100);
  assert.deepEqual(readEdit(edit), edit);
  assert.equal(readEdit({ ...edit, crop: { ...edit.crop, w: 65536 } }), undefined);
  assert.equal(readEdit({ ...edit, turns: 4 }), undefined);
});
test("queued edits and read-only desktop definitions survive a cold start and replay to the dedicated route", async (t) => {
  nativeCatalog(t);
  const map = new Map(),
    server = "https://suzaku.test";
  const open = () =>
    new OfflineLibrary(server, {
      getString: (key) => map.get(key),
      set: (key, v) => map.set(key, v),
      remove: (key) => map.delete(key),
    });
  const lib = open();
  lib.setSummary(
    normalizeLibraryInfo({ imageEditVersion: 1, smartFolders: [{ id: "s", name: "Art" }], actions: templates }),
  );
  lib.upsert(items);
  const imageEdit = rotate(identity);
  lib.enqueueEdit("a", { imageEdit });
  assert.equal(await lib.indexed, true);
  const cold = open();
  assert.equal(await cold.indexed, true);
  assert.equal(cold.summary.actions.length, 3);
  assert.equal(cold.summary.smartFolders[0].id, "s");
  assert.equal((await cold.searchAsync({})).find((i) => i.id === "a").imageEdit.turns, 1);
  const calls = [];
  const old = globalThis.fetch;
  t.after(() => {
    globalThis.fetch = old;
  });
  globalThis.fetch = async (url, opts) => {
    calls.push([String(url), JSON.parse(opts.body)]);
    return Response.json({ status: "success", data: { ...items[0], imageEdit } });
  };
  await cold.flush(new PhoenixClient(server, "test"), () => true);
  assert.deepEqual(calls, [[server + "/api/item/image-edit", { id: "a", imageEdit }]]);
  assert.equal(cold.queue.length, 0);
  assert.deepEqual(cold.getItem("a").imageEdit, imageEdit);
});

import { filterRanking, localSimilarity } from "../src/ui/similarity.ts";
import { editAvailability } from "../src/ui/imageEdit.ts";

test("the desktop ranking keeps its order, supports refinement, and never uses offline shape limits", () => {
  const source = { ...items[0], palettes: [{ color: [255, 0, 0], ratio: 1 }] };
  const filters = { omit: source.id, rating_set: 17 };
  const fallback = localSimilarity(source, filters);
  assert.equal(fallback.colorFamily, "red");
  assert.deepEqual(fallback.filters.ratio, { min: 1.6, max: 2.5 });
  assert.equal(filters.ratio, undefined);
  assert.equal(localSimilarity(undefined, filters), undefined);
  const other = { ...items[0], id: "other" };
  const ranked = [items[1], source, other];
  assert.deepEqual(filterRanking(ranked, compileSearch("", folders, now, filters).options), [items[1], other]);
  assert.deepEqual(filterRanking(ranked, compileSearch("rating:4", folders, now, filters).options), [other]);
  assert.deepEqual(filterRanking([], {}), []);
});

test("similar requests use the paired bearer, are abortable and reject malformed or oversized answers", async (t) => {
  const prior = globalThis.fetch;
  t.after(() => { globalThis.fetch = prior; });
  const client = new PhoenixClient("https://suzaku.test", "test");
  const controller = new AbortController();
  globalThis.fetch = async (url, init) => {
    assert.equal(String(url), "https://suzaku.test/api/item/similar");
    assert.equal(init.headers.Authorization, "Bearer test");
    assert.equal(init.method, "POST");
    assert.deepEqual(JSON.parse(init.body), { id: "a" });
    assert.equal(init.signal, controller.signal);
    return new Promise((_, reject) => init.signal.addEventListener("abort", () => reject(Error("cancelled"))));
  };
  const pending = client.similar("a", controller);
  controller.abort();
  await assert.rejects(pending, /cancelled/);
  for (const data of [null, Array(241).fill(items[0]), [null]]) {
    globalThis.fetch = async () => Response.json({ status: "success", data });
    await assert.rejects(client.similar("a", new AbortController()));
  }
  globalThis.fetch = async () => Response.json({ status: "success", data: [] });
  assert.deepEqual(await client.similar("a", new AbortController()), []);
});

test("format capabilities are additive and video and animation have explicit reasons", () => {
  const stats = normalizeLibraryInfo({ imageEditVersion: 1, extendedImageEdits: true, similarVersion: 1 });
  assert.equal(stats.similarVersion, 1);
  assert.equal(editAvailability("image", "jpg", false), "");
  for (const ext of ["heic", "heif", "webp"]) {
    assert.equal(editAvailability("image", ext, stats.extendedImageEdits), "");
    assert.match(editAvailability("image", ext, false), /Update/);
  }
  assert.match(editAvailability("animated_image", "gif", true), /animation/);
  assert.match(editAvailability("video", "mp4", true), /video/);
});

test("dirty Cancel compares with the saved edit and protects export navigation", () => {
  for (const edit of [rotate(identity), cropTo(identity, 1024, 768, 1), { ...identity, flip_h: true }]) {
    assert.equal(cancelEdit(edit, structuredClone(edit), false, false), "close");
    assert.equal(cancelEdit(identity, edit, false, false), "confirm");
    assert.equal(cancelEdit(edit, identity, false, false), "confirm");
    assert.equal(cancelEdit(identity, edit, true, false), "back");
    assert.equal(cancelEdit(identity, edit, true, true), "wait");
  }
});

test("Reset toggles the full crop, rotation, flip and selected preset until another edit", () => {
  const saved = cropTo(rotate({ ...identity, flip_h: true }), 1024, 768, 4 / 5);
  const start = { edit: saved, ratio: 2 };
  const cleared = resetDraft(start);
  assert.deepEqual([cleared.edit, cleared.ratio], [identity, 0]);
  assert.deepEqual(resetDraft(cleared), start);
  const rotated = { edit: rotate(cleared.edit), ratio: 0 };
  assert.deepEqual(resetDraft(resetDraft(rotated)), rotated);
});
