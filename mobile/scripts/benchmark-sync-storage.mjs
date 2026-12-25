// Measures what one full offline sync costs on the phone's storage: MMKV bytes written and
// retained, SQLite write transactions, and the SQLite file size. Node stands in for the native
// module with node:sqlite (WAL, one transaction per catalog call, as Catalog.swift/.kt do).
//   node scripts/benchmark-sync-storage.mjs [items=10000]
import { DatabaseSync } from "node:sqlite";
import { mkdtempSync, rmSync, statSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { storage } from "../src/ui/storage.ts";

const total = Number(process.argv[2] ?? 10_000);
const dir = mkdtempSync(join(tmpdir(), "suzaku-sync-bench-"));
const file = join(dir, "catalog.db");
const db = new DatabaseSync(file);
db.exec("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON");
let commits = 0, calls = 0;
setNativeModuleForTests({
  catalog: async (_server, request, rebuild) => {
    if (rebuild) for (const t of db.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'words_%'").all()) {
      db.exec(`DROP TABLE IF EXISTS "${t.name}"`);
    }
    const batch = JSON.parse(request);
    calls++;
    if (batch.some(([sql]) => !/^\s*(SELECT|WITH)\b/i.test(sql))) commits++;
    const out = [];
    db.exec("BEGIN");
    try {
      for (const [sql, rows = [[]]] of batch) {
        const stmt = db.prepare(sql);
        for (const values of rows) for (const row of stmt.all(...values)) {
          const value = Object.values(row)[0];
          if (value !== null && value !== undefined) out.push(String(value));
        }
      }
      db.exec("COMMIT");
    } catch (error) { db.exec("ROLLBACK"); throw error; }
    return JSON.stringify(out);
  },
});

const utf8 = s => Buffer.byteLength(s, "utf8");
let written = 0;
const retained = new Map();
const set = storage.set.bind(storage), remove = storage.remove.bind(storage);
storage.set = (key, value) => { written += utf8(key) + utf8(value); retained.set(key, utf8(key) + utf8(value)); set(key, value); };
storage.remove = key => { retained.delete(key); return remove(key); };

const item = n => ({
  id: "ITEM" + String(n).padStart(8, "0"), name: `Set ${n % 300} photo ${n}`, ext: n % 7 ? "jpg" : "mp4",
  kind: n % 7 ? "image" : "video", size: 1_000_000 + n, width: 3000, height: 2000, star: n % 6,
  tags: [`cosplayer-${n % 200}`, `series-${n % 50}`, "outdoor"], folders: [`F${n % 400}`],
  palettes: [{ color: [200, 120, 90], ratio: 0.4 }, { color: [30, 30, 40], ratio: 0.3 }],
  createdAt: 1_700_000_000_000 + n * 1000, modifiedAt: 1_700_000_000_000 + n * 1000,
  url: n % 3 ? "" : `https://example.test/${n}`, annotation: n % 5 ? "" : "note " + n,
  favourite: n % 11 === 0, seen: n % 2 === 0, trashed: false, blake3: n.toString(16).padStart(64, "0"),
});
const rows = Array.from({ length: total }, (_, n) => item(n));
// Delta ids are numbers on the wire; keep the cursor monotonic for the stand-in.
const client = { syncDelta: async (since, limit, afterId) => {
  const start = since === undefined ? 0 : rows.findIndex(r => r.modifiedAt > since || (r.modifiedAt === since && Number(r.id.slice(4)) > (afterId ?? 0)));
  const from = start < 0 ? rows.length : start;
  const page = rows.slice(from, from + limit);
  const last = page.at(-1);
  return { items: page, deletedIds: [], serverEpoch: 1, hasMore: from + limit < rows.length,
    nextSince: last?.modifiedAt ?? since ?? 0, nextAfterId: last ? Number(last.id.slice(4)) : 0 };
} };

const server = "https://bench.test";
const lib = new OfflineLibrary(server);
await lib.sync(client);
await lib.indexedPage({}, 1, 0, () => true); // waits for the projection to settle
db.exec("PRAGMA wal_checkpoint(TRUNCATE)");
const size = f => existsSync(f) ? statSync(f).size : 0;
const sqliteBytes = size(file) + size(file + "-wal");
const count = db.prepare("SELECT count(*) AS n FROM media").get().n;
console.log(JSON.stringify({
  items: total, indexedRows: count,
  mmkvWrittenMiB: +(written / 2 ** 20).toFixed(2),
  mmkvRetainedMiB: +([...retained.values()].reduce((a, b) => a + b, 0) / 2 ** 20).toFixed(2),
  sqliteMiB: +(sqliteBytes / 2 ** 20).toFixed(2),
  sqliteWriteTransactions: commits, catalogCalls: calls,
}));
rmSync(dir, { recursive: true, force: true });
