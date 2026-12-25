// Every unseeded browse order matches a `browse*` index read forwards or backwards, so a page
// filtered only by trash state and flags walks it without sorting; ascending orders reverse their
// tie-breaks, and the in-memory comparators order ties the same way.
import { DatabaseSync } from "node:sqlite";
import assert from "node:assert/strict";
import test from "node:test";
import { schema, selectCatalog, updateCatalog } from "../src/ui/catalog.ts";
import { compareForCatalog, compileCollectionQuery, createCollectionQuery } from "../src/ui/collections/query.ts";
import { compareItemsBySort, shuffleKey } from "../src/ui/logic.ts";

function run(db, batch) {
  const out = [];
  for (const [sql, rows = [[]]] of batch) {
    const stmt = db.prepare(sql);
    for (const values of rows) for (const row of stmt.all(...values)) out.push(String(Object.values(row)[0]));
  }
  return out;
}
const plan = (db, [sql, rows = [[]]]) => db.prepare("EXPLAIN QUERY PLAN " + sql).all(...rows[0]).map((r) => r.detail).join(" | ");

// Few distinct values per key, so most rows tie on the sort key and the tie-breaks decide.
const ROWS = Array.from({ length: 240 }, (_, n) => ({
  id: "m" + String((n * 37) % 240).padStart(3, "0"), name: "Frame " + (n % 9), ext: "jpg", kind: "image",
  size: 1000 * (n % 3), width: 640, height: 480, star: n % 4, tags: [], folders: [], url: "", annotation: "",
  palettes: [], seen: false, trashed: false, createdAt: 50_000 + 10 * (n % 5), modifiedAt: 90_000 + 10 * (n % 4),
}));
// Rows without a modification time sort as 0, as the catalog stores them, not by creation time.
const ITEMS = ROWS.map((row, n) => (n % 31 === 0 ? { ...row, modifiedAt: undefined, createdAt: 95_000 + n } : row));
const SORTS = ["created", "modified", "name", "size", "rating", "random"].flatMap((key) =>
  ["asc", "desc"].map((direction) => ({ key, direction })));

function database(t) {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  run(db, schema);
  run(db, updateCatalog(ITEMS.map((i) => [i.id, i]), 1));
  return db;
}

const INDEX = { created: "browse0", rating: "browse1", name: "browse7", size: "browse8", random: "browse9", modified: "browse12" };

test("every unseeded browse order reads its own index in order, with no sort step", (t) => {
  const db = database(t);
  for (const sort of SORTS) for (const trash of [false, true]) {
    const detail = plan(db, selectCatalog({ sortSpec: sort }, 60, 0, trash));
    const label = `${sort.key} ${sort.direction}${trash ? " (trash)" : ""}`;
    assert.match(detail, new RegExp(`USING (COVERING )?INDEX ${INDEX[sort.key]}\\b`), `${label}: ${detail}`);
    assert.doesNotMatch(detail, /TEMP B-TREE/, `${label} sorts: ${detail}`);
  }
  // A flag filter walks an index and filters rows; it no longer sorts.
  const flags = { favourite: true, unseenOnly: true, filter: "untagged", kind: "video", formats: ["jpg"], shape: "square",
    rating: { mode: "exact", stars: 3 }, colorFamily: "red" };
  for (const [name, value] of Object.entries(flags)) for (const sort of SORTS) {
    const detail = plan(db, selectCatalog({ sortSpec: sort, [name]: value }, 60, 0));
    assert.doesNotMatch(detail, /TEMP B-TREE/, `${name} ${sort.key} ${sort.direction} sorts: ${detail}`);
  }
  // A seeded random order is an expression and still sorts.
  assert.match(plan(db, selectCatalog({ sortSpec: { key: "random", direction: "asc", seed: 7 } }, 60, 0)), /TEMP B-TREE/);
});

test("SQLite and both in-memory comparators order ties identically for every key and direction", (t) => {
  const db = database(t);
  for (const sort of [...SORTS, { key: "random", direction: "asc", seed: 7 }, { key: "random", direction: "desc", seed: 7 }]) {
    const sqlIds = run(db, [selectCatalog({ sortSpec: sort }, ITEMS.length, 0)]);
    const label = `${sort.key} ${sort.direction}${sort.seed === undefined ? "" : " seed " + sort.seed}`;
    assert.deepEqual([...ITEMS].sort((a, b) => compareForCatalog(a, b, sort)).map((i) => i.id), sqlIds, "compareForCatalog " + label);
    if (sort.key !== "random" || sort.seed === undefined) {
      assert.deepEqual([...ITEMS].sort((a, b) => compareItemsBySort(a, b, sort)).map((i) => i.id), sqlIds, "compareItemsBySort " + label);
    }
    // A later page continues exactly where the first left off.
    const pages = [...run(db, [selectCatalog({ sortSpec: sort }, 100, 0)]), ...run(db, [selectCatalog({ sortSpec: sort }, 200, 100)])];
    assert.deepEqual(pages, sqlIds, "paging " + label);
  }
  // The collection query compiler uses the same comparator.
  const compiled = compileCollectionQuery(createCollectionQuery({ kind: "all" }, { sort: { key: "size", direction: "asc" } }), []);
  assert.deepEqual([...ITEMS].sort(compiled.compare).map((i) => i.id), run(db, [selectCatalog(compiled.toBrowseOptions(), ITEMS.length, 0)]));
});

test("unseeded random breaks a shuffle-key tie by id in the order's direction", (t) => {
  // These two ids share a shuffle key (found by search), so only the id tie-break orders them.
  const pair = ["r66999", "r916676"].map((id) => ({ ...ROWS[0], id }));
  assert.equal(shuffleKey(pair[0].id), shuffleKey(pair[1].id));
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  run(db, schema);
  run(db, updateCatalog(pair.map((i) => [i.id, i]), 1));
  for (const direction of ["asc", "desc"]) {
    const sort = { key: "random", direction };
    const sqlIds = run(db, [selectCatalog({ sortSpec: sort }, 10, 0)]);
    assert.deepEqual(sqlIds, direction === "asc" ? ["r66999", "r916676"] : ["r916676", "r66999"]);
    assert.deepEqual([...pair].sort((a, b) => compareForCatalog(a, b, sort)).map((i) => i.id), sqlIds, "compareForCatalog " + direction);
    assert.deepEqual([...pair].sort((a, b) => compareItemsBySort(a, b, sort)).map((i) => i.id), sqlIds, "compareItemsBySort " + direction);
  }
});
