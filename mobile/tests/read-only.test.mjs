import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import { NetworkError, SuzakuApiError } from "../src/ui/api.ts";
import { createCollectionQuery, syncDeleteSmartFolder, syncSaveSmartFolder } from "../src/ui/collections/index.ts";
import { CommentsCache, CommentsSyncQueue } from "../src/ui/comments.ts";
import { normalizeLibraryInfo } from "../src/ui/protocol.ts";
import {
  READ_ONLY_MESSAGE,
  READ_ONLY_STATUS,
  announceReadOnly,
  isReadOnlyError,
  latchIfReadOnlyResult,
  runReadOnlyGuardedWrite,
  watchReadOnly,
} from "../src/ui/readOnly.ts";

const source = name => fs.readFileSync(new URL(`../src/ui/${name}`, import.meta.url), "utf8");

function makeMemoryKv() {
  const map = new Map();
  return {
    getString: key => map.get(key),
    set: (key, value) => map.set(key, value),
    remove: key => map.delete(key),
  };
}

test("a queued comment waits for Read-Only Mode to end instead of failing", async () => {
  const queue = new CommentsSyncQueue(null);
  const cache = new CommentsCache(null);
  const server = "http://desk:47120";
  queue.enqueueAdd(server, "a", "local-1", "note", { kind: "item" }, 1);
  const locked = { addComment: async () => { throw new SuzakuApiError("Read-Only Mode is on", READ_ONLY_STATUS); } };
  await assert.rejects(queue.replay(server, locked, cache), isReadOnlyError);
  assert.equal(queue.hasPending(server), true);
  assert.ok(queue.entries(server).every(op => op.error === undefined));
  const comment = { id: "c1", itemId: "a", annotation: "note", createdAt: 1, lastModified: 1, kind: "item" };
  await queue.replay(server, { addComment: async () => ({ comment }) }, cache);
  assert.equal(queue.hasPending(server), false);
});

test("a refused edit is announced until its listener is gone", () => {
  const seen = [];
  const stop = watchReadOnly(text => seen.push(text));
  announceReadOnly();
  stop();
  announceReadOnly();
  assert.deepEqual(seen, [READ_ONLY_MESSAGE]);
});

test("runReadOnlyGuardedWrite blocks upfront when latched and latches + normalizes 423 errors", async () => {
  let latched = false;
  const guard = {
    isReadOnly: () => latched,
    latchReadOnly: () => { latched = true; },
  };

  // Writable: succeeds and does not latch.
  const ok = await runReadOnlyGuardedWrite(guard, async () => "saved");
  assert.equal(ok, "saved");
  assert.equal(latched, false);

  // Non-423 errors propagate untouched without latching.
  const netErr = new NetworkError("offline");
  await assert.rejects(
    runReadOnlyGuardedWrite(guard, async () => { throw netErr; }),
    err => err === netErr,
  );
  assert.equal(latched, false);

  const conflictErr = new SuzakuApiError("conflict", 409);
  await assert.rejects(
    runReadOnlyGuardedWrite(guard, async () => { throw conflictErr; }),
    err => err === conflictErr,
  );
  assert.equal(latched, false);

  // 423 Locked from desktop: latches Read-Only Mode and normalizes to READ_ONLY_MESSAGE.
  await assert.rejects(
    runReadOnlyGuardedWrite(guard, async () => {
      throw new SuzakuApiError("Read-Only Mode is on in Suzaku Desktop; turn it off", READ_ONLY_STATUS);
    }),
    err => err instanceof Error && err.message === READ_ONLY_MESSAGE,
  );
  assert.equal(latched, true);

  // Once latched, subsequent writes fail upfront without calling the server.
  let called = false;
  await assert.rejects(
    runReadOnlyGuardedWrite(guard, async () => {
      called = true;
      return "should not run";
    }),
    err => err instanceof Error && err.message === READ_ONLY_MESSAGE,
  );
  assert.equal(called, false);
});

test("syncSaveSmartFolder and syncDeleteSmartFolder 423 results latch Read-Only Mode", async () => {
  const kv = makeMemoryKv();
  const preset = {
    id: "desktop:sf-1",
    name: "Favorites",
    query: createCollectionQuery({ kind: "all" }),
    createdAt: 1,
    updatedAt: 1,
  };
  const lockedClient = {
    createSmartFolder: async () => { throw new SuzakuApiError("locked", READ_ONLY_STATUS); },
    updateSmartFolder: async () => { throw new SuzakuApiError("locked", READ_ONLY_STATUS); },
    deleteSmartFolder: async () => { throw new SuzakuApiError("locked", READ_ONLY_STATUS); },
    libraryInfo: async () => ({ smartFolders: [] }),
  };

  let latched = false;
  const saveResult = latchIfReadOnlyResult(
    await syncSaveSmartFolder({
      preset,
      libraryKey: "lib-1",
      folders: [],
      demoMode: false,
      online: true,
      client: lockedClient,
      kv,
    }),
    () => { latched = true; },
  );
  assert.equal(saveResult.ok, false);
  assert.equal(saveResult.readOnly, true);
  assert.equal(latched, true);

  latched = false;
  const deleteResult = latchIfReadOnlyResult(
    await syncDeleteSmartFolder({
      presetId: "desktop:sf-1",
      libraryKey: "lib-1",
      demoMode: false,
      online: true,
      client: lockedClient,
      kv,
    }),
    () => { latched = true; },
  );
  assert.equal(deleteResult.ok, false);
  assert.equal(deleteResult.readOnly, true);
  assert.equal(latched, true);

  latched = false;
  const localOk = latchIfReadOnlyResult({ ok: true, synced: false }, () => { latched = true; });
  assert.equal(localOk.ok, true);
  assert.equal(latched, false);
});

test("normalizeLibraryInfo preserves explicit readOnlyMode false so the latch clears", () => {
  assert.equal(normalizeLibraryInfo({ readOnlyMode: true }).readOnlyMode, true);
  assert.equal(normalizeLibraryInfo({ readOnlyMode: false }).readOnlyMode, false);
  assert.equal(normalizeLibraryInfo({ read_only_mode: true }).readOnlyMode, true);
  assert.equal(normalizeLibraryInfo({ read_only_mode: false }).readOnlyMode, false);
  assert.equal(normalizeLibraryInfo({}).readOnlyMode, undefined);

  // Mirrors `checkReadOnly`: `readOnlyMode ?? !writable`.
  assert.equal(normalizeLibraryInfo({ readOnlyMode: false }).readOnlyMode ?? !false, false);
  assert.equal(normalizeLibraryInfo({ readOnlyMode: true }).readOnlyMode ?? !true, true);
  assert.equal(normalizeLibraryInfo({}).readOnlyMode ?? !false, true);
  assert.equal(normalizeLibraryInfo({}).readOnlyMode ?? !true, false);
});

test("every online write path in store and screens wires Read-Only Mode consistently", () => {
  const store = source("store.tsx");
  const body = name => {
    const from = store.indexOf(`const ${name} = useCallback(`);
    assert.ok(from > 0, name);
    return store.slice(from, store.indexOf("\n  }, [", from));
  };
  for (const name of ["addComment", "updateComment", "removeComment", "undoProposal"]) {
    assert.match(body(name), /runReadOnlyGuardedWrite\(/, name);
  }
  assert.match(body("editMany"), /readOnlyRef\.current/, "editMany");
  assert.match(body("editMany"), /waiting\.has\(e\.id\)/, "editMany undo of waiting edit");
  assert.match(store, /uploadItem: async upload => \{[\s\S]{0,900}readOnlyRef\.current/);
  assert.match(store, /saveCopy:async[\s\S]{0,400}runReadOnlyGuardedWrite\(/);
  assert.match(store, /captureVideoFrame: async[\s\S]{0,400}runReadOnlyGuardedWrite\(/);
  assert.match(store, /resetItemThumbnail: async[\s\S]{0,400}runReadOnlyGuardedWrite\(/);
  assert.match(store, /updateMatching:async[\s\S]{0,600}if \(write && readOnlyRef\.current\)[\s\S]{0,300}runReadOnlyGuardedWrite\(/);
  assert.match(store, /undoBatch:async[\s\S]{0,400}runReadOnlyGuardedWrite\(/);
  assert.match(store, /savePreset: async[\s\S]{0,200}latchIfReadOnlyResult\(/);
  assert.match(store, /deletePreset: async[\s\S]{0,200}latchIfReadOnlyResult\(/);
  assert.match(store, /trashItems: ids => .*return editMany\(/);
  assert.match(store, /await checkReadOnly\(s, writable\)/);
  assert.match(store, /!s\.failed && !readOnlyRef\.current &&/);

  // Polish nits wired cleanly.
  const grid = source("screens/Grid.tsx");
  assert.match(grid, /if \(!store\.batchRestore\(\)\) return;\s*void triggerHaptic\("success"\)/);
  const viewer = source("screens/ViewerScreen.tsx");
  assert.match(viewer, /if \(store\.readOnlyMode\) \{\s*show\(readOnlyMessage\(\)\);/);
  assert.match(viewer, /if \(store\.addTag\(item\.id,\s*tag\)\) storage\.set\(/);
  const comments = source("comments.ts");
  assert.match(comments, /s === READ_ONLY_STATUS/);
});
