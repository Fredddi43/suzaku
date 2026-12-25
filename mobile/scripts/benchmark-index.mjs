// node scripts/benchmark-index.mjs [rows] [temporary db path]
// Synthetic data. Measures the exact SQLite query plan returning bounded IDs, excluding hydration.
import { DatabaseSync } from "node:sqlite";
import { searchCatalog } from "../src/ui/catalog.ts";
import { workload, probes } from "./index-workload.ts";
const n = Number(process.argv[2] ?? 1_500_000);
if (!Number.isSafeInteger(n) || n < 1) throw Error("Invalid size");
const db = new DatabaseSync(process.argv[3] ?? ":memory:");
db.exec("PRAGMA temp_store=MEMORY; PRAGMA cache_size=-32768; BEGIN;");
if (!process.argv.includes("--reuse")) {
  for (const [sql] of workload(n)) db.exec(sql);
  db.exec("COMMIT;");
} else db.exec("ROLLBACK;");
for (const [label,options] of probes) {
  const times = [];
  let count;
  for(let i=0;i<11;i++) {
    const start = performance.now();
    count = (await searchCatalog(options,600,0,false,undefined,async ([sql,[args]])=>db.prepare(sql).all(...args))).length;
    times.push(performance.now()-start);
  }
  console.log(label,count,"first ms",times[0].toFixed(2),"median ms",times.sort((a,b)=>a-b)[5].toFixed(2));
}
db.close();
