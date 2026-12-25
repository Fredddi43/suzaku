import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { NetworkError, PhoenixClient, SuzakuApiError } from "../src/ui/api.ts";
import {
  CommentsCache,
  CommentsSyncQueue,
  anchorFromComment,
  layoutRegionCallout,
  normalizeComments,
  parseCommentTimestamp,
} from "../src/ui/comments.ts";
import { normalizeDelta, normalizeItem } from "../src/ui/protocol.ts";

function fakeDesktop(t, routes) {
  const original = globalThis.fetch;
  t.after(() => { globalThis.fetch = original; });
  const calls = [];
  globalThis.fetch = async (url, options = {}) => {
    const u = new URL(url);
    const key = (options.method ?? "GET") + " " + u.pathname;
    const body = options.body ? JSON.parse(options.body) : undefined;
    const headers = Object.fromEntries(new Headers(options.headers ?? {}).entries());
    calls.push({ key, body, headers, query: Object.fromEntries(u.searchParams) });
    const route = routes[key];
    if (!route) return Response.json({ status: "error", error: "no route " + key }, { status: 404 });
    const out = await route(body, u, headers);
    if (out instanceof Response) return out;
    return Response.json({ status: "success", data: out });
  };
  return calls;
}

function makeStorage(initial = {}) {
  const data = new Map(Object.entries(initial));
  let reads = 0;
  let writes = 0;
  return {
    data,
    get reads() { return reads; },
    get writes() { return writes; },
    getItem(key) {
      reads++;
      return data.get(key) ?? null;
    },
    setItem(key, value) {
      writes++;
      data.set(key, value);
    },
  };
}

test("comments are listed, added, updated and removed with Eagle's field names", async (t) => {
  const region = { id: "C1", itemId: 7, kind: "region", x: 10, y: 20, width: 30, height: 40, annotation: "sleeve", createdAt: 1, lastModified: 2 };
  const calls = fakeDesktop(t, {
    "GET /api/item/comments": () => ({ itemId: 7, comments: [region, { id: "C2", kind: "time", duration: 12.5, annotation: "drop" }, { id: "bad", kind: "region", x: 1 }] }),
    "POST /api/item/comment/add": (body) => ({ comment: { ...region, id: "C3", annotation: body.annotation }, changeSetId: 1700000000000001 }),
    "POST /api/item/comment/update": (body) => ({ comment: { ...region, annotation: body.annotation }, changeSetId: "42" }),
    "POST /api/item/comment/remove": () => ({ removed: "C1", changeSetId: 43 }),
  });
  const client = new PhoenixClient("http://127.0.0.1:18888", "tok");

  const list = await client.comments("EAGLEID");
  assert.deepEqual(list.map(c => [c.id, c.kind]), [["C1", "region"], ["C2", "time"]], "malformed entries are dropped");
  assert.equal(list[0].itemId, "7");
  assert.equal(list[1].duration, 12.5);
  assert.equal(calls[0].query.id, "EAGLEID");

  const added = await client.addComment("7", "collar", { kind: "region", x: 1, y: 2, width: 3, height: 4 });
  assert.deepEqual(calls[1].body, { itemId: "7", annotation: "collar", kind: "region", x: 1, y: 2, width: 3, height: 4 });
  assert.equal(added.comment.annotation, "collar");
  assert.equal(added.changeSetId, "1700000000000001");

  await client.addComment("7", "whole item");
  assert.deepEqual(calls[2].body, { itemId: "7", annotation: "whole item", kind: "item" });

  const updated = await client.updateComment("7", "C1", { annotation: "cuff" });
  assert.deepEqual(calls[3].body, { itemId: "7", commentId: "C1", annotation: "cuff" }, "geometry is kept when left out");
  assert.equal(updated.changeSetId, "42");
  await client.updateComment("7", "C1", { anchor: { kind: "time", duration: 3 } });
  assert.deepEqual(calls[4].body, { itemId: "7", commentId: "C1", kind: "time", duration: 3 });

  assert.equal(await client.removeComment("7", "C1"), "43");
  assert.deepEqual(calls[5].body, { itemId: "7", commentId: "C1" });
});

test("comment lists from item info and commentCount fields normalize cleanly", () => {
  const comments = normalizeComments([{ id: "A", annotation: "note" }, null, { id: "", kind: "item" }]);
  assert.deepEqual(comments.map(c => [c.id, c.kind, c.annotation]), [["A", "item", "note"]]);

  const item = normalizeItem({ id: "I1", name: "photo", ext: "jpg", commentCount: 4 });
  assert.equal(item.commentCount, 4);
  const delta = normalizeDelta({
    items: [{ id: "I1", name: "photo", ext: "jpg", commentCount: 0 }],
    deletedIds: [],
    serverEpoch: 1,
    nextSince: 1,
    nextAfterId: 1,
    hasMore: false,
  });
  assert.equal(delta.items[0].commentCount, 0);
});

test("PhoenixClient.comments sends If-None-Match, reuses 304 responses, and invalidates on writes", async (t) => {
  let version = 1;
  const calls = fakeDesktop(t, {
    "GET /api/item/comments": (_body, _u, headers) => {
      const etag = `W/"comments-7-v${version}"`;
      if (headers["if-none-match"] === etag) {
        return new Response(null, { status: 304, headers: { ETag: etag } });
      }
      return new Response(
        JSON.stringify({
          status: "success",
          data: { itemId: 7, comments: [{ id: "C1", kind: "item", annotation: `v${version}` }] },
        }),
        { status: 200, headers: { "Content-Type": "application/json", ETag: etag } },
      );
    },
    "POST /api/item/comment/add": (body) => {
      version++;
      return { comment: { id: "C2", kind: "item", annotation: body.annotation }, changeSetId: 99 };
    },
  });
  const client = new PhoenixClient("http://127.0.0.1:18888", "tok");
  const first = await client.comments("7");
  assert.equal(first[0].annotation, "v1");
  assert.equal(calls[0].headers["if-none-match"], undefined);

  const second = await client.comments("7");
  assert.equal(second[0].annotation, "v1");
  assert.equal(calls[1].headers["if-none-match"], 'W/"comments-7-v1"');

  await client.addComment("7", "fresh");
  const third = await client.comments("7");
  assert.equal(calls[3].headers["if-none-match"], undefined, "write invalidated ETag cache");
  assert.equal(third[0].annotation, "v2");
});

test("CommentsCache loads once and skips MMKV writes for empty or unchanged comment lists", () => {
  const initialComment = { id: "C1", itemId: "i1", kind: "item", annotation: "hello", createdAt: 1, lastModified: 2 };
  const store = makeStorage({
    "suzaku:comments-cache:v1": JSON.stringify({ i1: [initialComment] }),
  });
  const cache = new CommentsCache(store);

  // 50 swipes over 0-comment items perform 1 initial read and 0 MMKV writes.
  for (let i = 0; i < 50; i++) {
    const res = cache.set(`empty-${i}`, []);
    assert.equal(res.length, 0);
  }
  assert.equal(store.reads, 1);
  assert.equal(store.writes, 0);

  // Setting an identical comment list on an already cached item also skips MMKV rewrite.
  cache.set("i1", [{ ...initialComment }]);
  assert.equal(store.writes, 0);

  // Real mutation flushes once; clearing to empty flushes once.
  cache.upsert("i1", { ...initialComment, annotation: "edited", lastModified: 3 });
  assert.equal(store.writes, 1);
  cache.remove("i1", "C1");
  assert.equal(store.writes, 2);
  cache.remove("i1", "C1");
  assert.equal(store.writes, 2);
});

test("CommentsSyncQueue persists offline mutations, overlays server reads, coalesces local ops, and replays in order", async () => {
  const store = makeStorage();
  const serverUrl = "http://desktop.local:47120";
  const cache = new CommentsCache(store);
  const serverExisting = { id: "S1", itemId: "item-1", kind: "item", annotation: "from desktop", createdAt: 10, lastModified: 10 };
  const serverToRemove = { id: "S2", itemId: "item-1", kind: "time", duration: 8, annotation: "old timestamp", createdAt: 11, lastModified: 11 };
  cache.set("item-1", [serverExisting, serverToRemove]);

  const queue1 = new CommentsSyncQueue(store);
  // 1. Add a local comment, then edit it offline -> coalesces into the single add.
  const localAdded = queue1.enqueueAdd(serverUrl, "item-1", "local-1", "draft note", { kind: "region", x: 5, y: 6, width: 20, height: 30 }, 100);
  cache.upsert("item-1", localAdded);
  queue1.enqueueUpdate(serverUrl, "item-1", "local-1", { annotation: "refined region note" }, 110);

  // 2. Add a second local comment and delete it before reconnect -> cancels out completely.
  const ephemeral = queue1.enqueueAdd(serverUrl, "item-1", "local-2", "mistake", { kind: "item" }, 120);
  cache.upsert("item-1", ephemeral);
  queue1.enqueueRemove(serverUrl, "item-1", "local-2");
  cache.remove("item-1", "local-2");

  // 3. Edit S1 and remove S2 offline.
  queue1.enqueueUpdate(serverUrl, "item-1", "S1", { annotation: "updated offline" }, 130);
  queue1.enqueueRemove(serverUrl, "item-1", "S2");

  // Simulate app restart before reconnect: reload from persisted storage.
  const reloadedQueue = new CommentsSyncQueue(store);
  const reloadedCache = new CommentsCache(store);
  assert.equal(reloadedQueue.hasPending(serverUrl), true);

  // Before replay completes, overlaying pending ops onto raw server comments preserves all offline edits!
  const overlaid = reloadedQueue.applyPendingToList(serverUrl, "item-1", [serverExisting, serverToRemove]);
  assert.deepEqual(
    overlaid.map((c) => [c.id, c.kind, c.annotation]),
    [
      ["S1", "item", "updated offline"],
      ["local-1", "region", "refined region note"],
    ],
  );

  // Simulate transient network failure during replay: ops stay queued.
  const failingClient = {
    addComment: async () => { throw new NetworkError("offline"); },
    updateComment: async () => { throw new NetworkError("offline"); },
    removeComment: async () => { throw new NetworkError("offline"); },
  };
  await assert.rejects(() => reloadedQueue.replay(serverUrl, failingClient, reloadedCache), NetworkError);
  assert.equal(reloadedQueue.entries(serverUrl).length, 3);

  // Now reconnect and replay against desktop API.
  const replayedCalls = [];
  const liveClient = {
    async addComment(itemId, annotation, anchor) {
      replayedCalls.push(["add", itemId, annotation, anchor]);
      return {
        changeSetId: "101",
        comment: {
          id: "S3",
          itemId,
          kind: "region",
          x: anchor.x,
          y: anchor.y,
          width: anchor.width,
          height: anchor.height,
          annotation,
          createdAt: 200,
          lastModified: 200,
        },
      };
    },
    async updateComment(itemId, commentId, change) {
      replayedCalls.push(["update", itemId, commentId, change]);
      return {
        changeSetId: "102",
        comment: { ...serverExisting, annotation: change.annotation, lastModified: 210 },
      };
    },
    async removeComment(itemId, commentId) {
      replayedCalls.push(["remove", itemId, commentId]);
      if (commentId === "missing") throw new SuzakuApiError("not found", 404);
      return "103";
    },
  };

  const outcome = await reloadedQueue.replay(serverUrl, liveClient, reloadedCache);
  assert.equal(outcome.replayed, 3);
  assert.equal(reloadedQueue.hasPending(serverUrl), false);
  assert.deepEqual(replayedCalls, [
    ["add", "item-1", "refined region note", { kind: "region", x: 5, y: 6, width: 20, height: 30 }],
    ["update", "item-1", "S1", { annotation: "updated offline" }],
    ["remove", "item-1", "S2"],
  ]);

  const finalCached = reloadedCache.get("item-1");
  assert.deepEqual(
    finalCached.map((c) => [c.id, c.annotation]),
    [
      ["S1", "updated offline"],
      ["S3", "refined region note"],
    ],
  );
  assert.deepEqual(anchorFromComment(finalCached[1]), { kind: "region", x: 5, y: 6, width: 20, height: 30 });
});

test("parseCommentTimestamp accepts valid timestamps and rejects malformed input", () => {
  assert.equal(parseCommentTimestamp("0"), 0);
  assert.equal(parseCommentTimestamp("15"), 15);
  assert.equal(parseCommentTimestamp("0:15"), 15);
  assert.equal(parseCommentTimestamp("2:05"), 125);
  assert.equal(parseCommentTimestamp("1:02:30"), 3750);
  assert.equal(parseCommentTimestamp(" 0:04.5 "), 4.5);

  for (const bad of ["", "   ", "abc", "1:abc", "1:", ":15", "-5", "1:-2", "1:60", "1:99", "1:2:3:4", "NaN"]) {
    assert.equal(parseCommentTimestamp(bad), null, `expected null for ${JSON.stringify(bad)}`);
  }
});

test("layoutRegionCallout clamps right-edge overflow and flips above bottom-edge regions", () => {
  // Region near top-left has room below and to the right.
  const topLeft = layoutRegionCallout({ left: 24, top: 80, width: 40, height: 30 }, 390, 844, {
    topMargin: 60,
    bottomMargin: 96,
  });
  assert.equal(topLeft.left, 0);
  assert.equal(topLeft.top, 34);
  assert.equal(topLeft.bottom, undefined);

  // Region near right edge shifts callout left so it stays inside [12, 378].
  const rightEdge = layoutRegionCallout({ left: 330, top: 120, width: 44, height: 40 }, 390, 844, {
    topMargin: 60,
    bottomMargin: 96,
  });
  assert.ok(rightEdge.left < 0, `expected negative left shift, got ${rightEdge.left}`);
  assert.ok(330 + rightEdge.left + rightEdge.maxWidth <= 390 - 12);
  assert.ok(330 + rightEdge.left >= 12);

  // Region near bottom dock flips callout above the region box (`bottom = box.height + 4`).
  const bottomEdge = layoutRegionCallout({ left: 60, top: 710, width: 80, height: 40 }, 390, 844, {
    topMargin: 60,
    bottomMargin: 96,
  });
  assert.equal(bottomEdge.bottom, 44);
  assert.equal(bottomEdge.top, undefined);
});

test("store, inspector and viewer wire persistent comment cache, revision sync and safeguards", () => {
  const storeSource = readFileSync(new URL("../src/ui/store.tsx", import.meta.url), "utf8");
  const infoSource = readFileSync(new URL("../src/ui/screens/InfoScreen.tsx", import.meta.url), "utf8");
  const viewerSource = readFileSync(new URL("../src/ui/screens/ViewerScreen.tsx", import.meta.url), "utf8");

  assert.equal((storeSource.match(/new CommentsCache\(/g) ?? []).length, 1, "single persistent CommentsCache instance");
  assert.match(storeSource, /new CommentsSyncQueue\(/);
  assert.match(storeSource, /commentsRevision/);

  assert.doesNotMatch(infoSource, /\},\s*\[itemId,\s*store\]\)/, "InfoScreen must not refetch comments on every store state update");
  assert.match(infoSource, /\[itemId,\s*loadComments,\s*commentsRevision\]/);
  assert.match(infoSource, /parseCommentTimestamp\(commentTimeDraft\)/);
  assert.match(infoSource, /confirmDeleteCommentId/);
  assert.match(infoSource, /undo\.show\(tr\("info\.comment_deleted"\)/);

  assert.doesNotMatch(viewerSource, /\},\s*\[item\.id,\s*store\]\)/, "ViewerScreen must not refetch comments on every store state update");
  assert.match(viewerSource, /\[item\.id,\s*loadComments,\s*commentsRevision\]/);
  assert.match(viewerSource, /layoutRegionCallout\(/);
});
