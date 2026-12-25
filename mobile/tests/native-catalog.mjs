// A node:sqlite stand-in for the native catalog: one database per library that survives
// reopening the library, the same transaction per call, and `rebuild` dropping the file.
import { DatabaseSync } from "node:sqlite";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";

export function runBatch(db, batch) {
  const result = [];
  db.exec("BEGIN");
  try {
    for (const [sql, rows = [[]]] of batch) {
      const stmt = db.prepare(sql);
      for (const values of rows) for (const row of stmt.all(...values)) result.push(String(Object.values(row)[0]));
    }
    db.exec("COMMIT");
    return result;
  } catch (error) {
    db.exec("ROLLBACK");
    throw error;
  }
}

/** Installs the stand-in until the test ends. `state.calls` counts catalog calls, `state.rebuilds`
 * dropped files; `state.fail(batch, rebuild)` may throw to simulate a native failure. */
export function nativeCatalog(t, extra = {}) {
  const state = { dbs: new Map(), calls: 0, rebuilds: 0, batches: [], fail: undefined };
  state.db = (server) => {
    let db = state.dbs.get(server);
    if (!db) {
      db = new DatabaseSync(":memory:");
      state.dbs.set(server, db);
    }
    return db;
  };
  t.after(() => { setNativeModuleForTests(undefined); for (const db of state.dbs.values()) db.close(); });
  setNativeModuleForTests({
    ...extra,
    catalog: async (server, request, rebuild) => {
      const batch = JSON.parse(request);
      state.fail?.(batch, rebuild);
      state.calls++;
      state.batches.push(batch);
      if (rebuild) {
        state.dbs.get(server)?.close();
        state.dbs.delete(server);
        state.rebuilds++;
      }
      return JSON.stringify(runBatch(state.db(server), batch));
    },
  });
  return state;
}
