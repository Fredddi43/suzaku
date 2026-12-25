import assert from "node:assert/strict";
import test from "node:test";
import {
  CommentsCache,
  anchorFields,
  commentBadgeText,
  formatCommentTime,
  normalizeComment,
  normalizeComments,
  projectRegionBox,
} from "../src/ui/comments.ts";

test("formatCommentTime formats minutes and hours cleanly", () => {
  assert.equal(formatCommentTime(0), "0:00");
  assert.equal(formatCommentTime(9.8), "0:09");
  assert.equal(formatCommentTime(75), "1:15");
  assert.equal(formatCommentTime(3661), "1:01:01");
  assert.equal(formatCommentTime(-5), "0:00");
});

test("commentBadgeText labels item, region, and time comments", () => {
  const itemComment = normalizeComment({ id: "c1", itemId: "1", kind: "item", annotation: "Nice" });
  const regionComment = normalizeComment({
    id: "c2",
    itemId: "1",
    kind: "region",
    x: 10,
    y: 20,
    width: 50,
    height: 40,
    annotation: "Fix edge",
  });
  const timeComment = normalizeComment({
    id: "c3",
    itemId: "1",
    kind: "time",
    duration: 125,
    annotation: "Beat drop",
  });
  assert.ok(itemComment);
  assert.ok(regionComment);
  assert.ok(timeComment);
  assert.equal(commentBadgeText(itemComment), "Item");
  assert.equal(commentBadgeText(regionComment), "Region");
  assert.equal(commentBadgeText(timeComment), "2:05");
  assert.deepEqual(anchorFields({ kind: "time", duration: 125 }), { kind: "time", duration: 125 });
});

test("projectRegionBox maps source pixels onto letterboxed stage coordinates", () => {
  const comment = normalizeComment({
    id: "r1",
    itemId: "9",
    kind: "region",
    x: 100,
    y: 50,
    width: 200,
    height: 100,
    annotation: "Focus",
  });
  assert.ok(comment);
  // 1000x500 image inside 500x500 stage -> scale 0.5, rendered 500x250, offsetY 125.
  const box = projectRegionBox(comment, 1000, 500, 500, 500);
  assert.deepEqual(box, { left: 50, top: 150, width: 100, height: 50 });

  const nonRegion = normalizeComment({ id: "i1", itemId: "9", kind: "item", annotation: "Note" });
  assert.ok(nonRegion);
  assert.equal(projectRegionBox(nonRegion, 1000, 500, 500, 500), null);
});

test("CommentsCache persists comments offline and supports upsert/remove", () => {
  const backing = new Map();
  const storage = {
    getItem: (key) => backing.get(key) ?? null,
    setItem: (key, value) => {
      backing.set(key, value);
    },
  };
  const cacheA = new CommentsCache(storage);
  const c1 = normalizeComment({ id: "c1", itemId: "42", kind: "item", annotation: "First" });
  const c2 = normalizeComment({ id: "c2", itemId: "42", kind: "time", duration: 12, annotation: "Cue" });
  assert.ok(c1);
  assert.ok(c2);
  cacheA.set("42", [c1]);
  cacheA.upsert("42", c2);

  // Fresh instance reads from persisted storage (offline reload).
  const cacheB = new CommentsCache(storage);
  assert.equal(cacheB.get("42").length, 2);
  assert.equal(cacheB.get("42")[1].annotation, "Cue");

  cacheB.upsert("42", { ...c1, annotation: "Edited" });
  cacheB.remove("42", "c2");

  const cacheC = new CommentsCache(storage);
  assert.deepEqual(
    normalizeComments(cacheC.get("42")).map((c) => c.annotation),
    ["Edited"],
  );
});
