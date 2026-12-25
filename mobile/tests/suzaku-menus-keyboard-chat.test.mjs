// Menus close centrally, the keyboard opens only on a tap, and the Assistant keeps a real thread list.

import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import test from "node:test";

import { createTransientRegistry, routeSignature } from "../src/ui/chrome/transient.ts";
import { storage } from "../src/ui/storage.ts";
import { assistantActivity, changeHistory, latestApplied, outstanding, revertAfter, filterThreads, insertThread, loadThreads, previewItems, previewTarget, saveThreads, sortThreads, threadDateLabel, threadPreview, threadTitle, threadsToKeep, withProposalStatus } from "../src/ui/threads.ts";

const file = path => readFileSync(new URL(path, import.meta.url), "utf8");
const msg = (role, text, extra = {}) => ({ id: `${role}-${text}`, role, text, itemIds: [], ...extra });
const thread = (id, title, updatedAt, messages = []) => ({ id, title, updatedAt, messages });

test("each assistant thumbnail opens that file even if earlier matches are unavailable", () => {
  const ids = ["a", "removed", "b", "c"];
  const available = id => id !== "removed";
  assert.deepEqual(previewTarget(ids, "b", available), { ids: ["a", "b", "c"], index: 1 });
  assert.equal(previewTarget(ids, "removed", available), null);
});

test("preview rendering stops resolving files once the visible matches are filled", () => {
  const ids = Array.from({length: 10_000}, (_, i) => String(i));
  let reads = 0;
  const found = previewItems(ids, 7, id => {
    reads++;
    return id === "3" ? undefined : {id};
  });
  assert.deepEqual(found.map(f => f.id), ["0", "1", "2", "4", "5", "6", "7"]);
  assert.equal(reads, 8);
});

test("one registry closes every open surface and survives a closer that throws", () => {
  const registry = createTransientRegistry();
  const closed = [];
  registry.register(() => closed.push("menu"));
  registry.register(() => { throw new Error("stuck"); });
  const offPicker = registry.register(() => closed.push("picker"));
  registry.register(() => closed.push("sheet"));
  registry.dismissAll();
  assert.deepEqual(closed, ["menu", "picker", "sheet"]);
  offPicker();
  closed.length = 0;
  registry.dismissAll();
  assert.deepEqual(closed, ["menu", "sheet"]);
  assert.equal(registry.size(), 3);
});

test("a closer registered while dismissing is not run in the same pass", () => {
  const registry = createTransientRegistry();
  let late = 0;
  registry.register(() => { registry.register(() => { late += 1; }); });
  registry.dismissAll();
  assert.equal(late, 0);
});

test("route signature changes on push, pop and replace but not on a param-only update", () => {
  const a = { routes: [{ key: "home-1", name: "Home" }] };
  const pushed = { routes: [...a.routes, { key: "viewer-2", name: "Viewer" }] };
  assert.notEqual(routeSignature(a), routeSignature(pushed));
  assert.equal(routeSignature(pushed), routeSignature({ routes: [{ key: "home-1", name: "Home", params: { x: 1 } }, { key: "viewer-2", name: "Viewer" }] }));
  assert.notEqual(routeSignature(pushed), routeSignature(a));
  assert.equal(routeSignature(undefined), "");
});

test("the shell wires the registry to route changes, workspace changes and backgrounding", () => {
  const gate = file("../src/ui/chrome/SectionGate.tsx");
  assert.match(gate, /addListener\?\.\("state"/);
  assert.match(gate, /dismissTransient\(\)/);
  const context = file("../src/ui/chrome/ChromeContext.tsx");
  assert.match(context, /dismissTransient\(\);\s*commitWorkspaceView\(next\);/, "close the outgoing view before mounting the destination");
  assert.match(context, /watchBackground\(dismissTransient\)/);
  const frame = file("../src/ui/chrome/AppFrame.tsx");
  assert.match(frame, /useDismissOnNavigate\(\(\) => \{\s*setMenu\(null\);\s*setCallout\(null\);/);
  for (const screen of ["FoldersScreen", "LibraryScreen"]) {
    assert.match(file(`../src/ui/screens/${screen}.tsx`), /useDismissOnNavigate\(\(\) => setPicker\(null\)\)/, screen);
  }
  assert.match(file("../src/ui/screens/SearchScreen.tsx"), /useDismissOnNavigate\(\(\) => setPickingSimilar\(false\)\)/, "SearchScreen");
  assert.match(file("../src/ui/screens/AssistantScreen.tsx"), /useDismissOnNavigate\(\(\) => \{ setManagerOpen\(false\); setSheet\(null\); \}\)/);
});

test("nothing focuses a field except a tap on it", () => {
  const dir = new URL("../src/ui/", import.meta.url);
  const walk = d => readdirSync(d, { withFileTypes: true }).flatMap(e => e.isDirectory() ? walk(new URL(`${e.name}/`, d)) : [new URL(e.name, d)]);
  for (const url of walk(dir).filter(u => /\.tsx?$/.test(u.pathname))) {
    const text = readFileSync(url, "utf8");
    assert.doesNotMatch(text, /autoFocus/, `${url.pathname} must not auto-focus a field`);
  }
  // The one programmatic focus is the re-created search input after a tap on its summary.
  assert.equal((file("../src/ui/inputs.tsx").match(/\.focus\(\)/g) ?? []).length, 1);
});

test("every text input gets a Done bar, scroll dismissal and tap-outside dismissal natively", () => {
  const swift = file("../Modules/SuzakuNative/ios/KeyboardSupport.swift");
  assert.match(swift, /inputAccessoryView/);
  assert.match(swift, /UIPanGestureRecognizer/);
  assert.match(swift, /reloadInputViews\(\)/);
  assert.match(swift, /UITapGestureRecognizer/);
  assert.match(swift, /endEditing\(true\)/);
  assert.match(file("../Modules/SuzakuNative/ios/HybridSuzakuNative.swift"), /KeyboardSupport\.prepare\(view\.view\)/);
  assert.match(file("../Modules/SuzakuNative/src/SuzakuNative.nitro.ts"), /observeBackground/);
});

test("thread list orders newest first, previews the last message and stays stable on ties", () => {
  const a = thread("a", "Old", 100, [msg("user", "hello")]);
  const b = thread("b", "Newer", 300, [msg("user", "find   cats\nplease"), msg("assistant", "Found 12 cats.")]);
  const c = thread("c", "Tie", 100);
  assert.deepEqual(sortThreads([a, b, c]).map(t => t.id), ["b", "a", "c"]);
  assert.equal(threadPreview(b), "Found 12 cats.");
  assert.equal(threadPreview(a), "You: hello");
  assert.equal(threadPreview(c), "No messages yet");
  assert.equal(threadPreview(thread("p", "P", 1, [msg("assistant", "", { proposal: { summary: "Tag 3 files" } })])), "Tag 3 files");
  assert.equal(threadTitle(thread("t", "   ", 1)), "New Chat");
  assert.ok(threadPreview(thread("l", "L", 1, [msg("assistant", "x".repeat(500))])).length <= 140);
});

test("search matches the title and any message, all words required", () => {
  const list = [
    thread("a", "Trip planning", 3, [msg("user", "Find beach photos from Okinawa")]),
    thread("b", "Tags", 2, [msg("user", "tag the untagged files")]),
    thread("c", "New Chat", 1),
  ];
  assert.deepEqual(filterThreads(list, "okinawa beach").map(t => t.id), ["a"]);
  assert.deepEqual(filterThreads(list, "TAG").map(t => t.id), ["b"]);
  assert.deepEqual(filterThreads(list, "trip tag").map(t => t.id), []);
  assert.equal(filterThreads(list, "  ").length, 3);
});

test("date label: time today, Yesterday, weekday this week, then month and day", () => {
  const now = new Date(2026, 11, 13, 15, 0).getTime();
  const at = (y, m, d, h = 9) => new Date(y, m, d, h, 5).getTime();
  const time = ms => `T${new Date(ms).getHours()}`;
  assert.equal(threadDateLabel(at(2026, 11, 13), now, time), "T9");
  assert.equal(threadDateLabel(at(2026, 11, 12), now, time), "Yesterday");
  assert.equal(threadDateLabel(at(2026, 11, 9), now, time), "Wed");
  assert.equal(threadDateLabel(at(2026, 10, 2), now, time), "Nov 2");
  assert.equal(threadDateLabel(at(2025, 10, 2), now, time), "Nov 2, 2025");
  assert.equal(threadDateLabel(0, now, time), "");
});

test("persistence keeps the most recently updated chats, and Undo re-inserts without duplicating", () => {
  const many = Array.from({ length: 60 }, (_, i) => thread(`t${i}`, `Chat ${i}`, i));
  const kept = threadsToKeep(many, 50);
  assert.equal(kept.length, 50);
  assert.ok(kept.some(t => t.id === "t59") && !kept.some(t => t.id === "t0"));
  assert.deepEqual(kept.map(t => t.id), many.filter(t => kept.includes(t)).map(t => t.id), "stored order is unchanged");
  const pinned = threadsToKeep(many, 50, ["t0", null]);
  assert.equal(pinned.length, 50, "the cap still holds");
  assert.ok(pinned.some(t => t.id === "t0") && pinned.some(t => t.id === "t59") && !pinned.some(t => t.id === "t10"), "the open (or streaming) old chat takes a slot from the oldest kept one");
  const gone = thread("x", "Deleted", 500, [msg("user", "hi")]);
  const restored = insertThread([thread("y", "Other", 400)], gone);
  assert.deepEqual(restored.map(t => t.id), ["x", "y"]);
  assert.equal(insertThread(restored, gone).length, 2);
});

test("chat history follows the paired desktop and unscoped legacy actions never survive migration", () => {
  const messages = [msg("user", "review"), msg("assistant", "preview", {
    proposal: { id: "p", status: "proposed", itemIds: ["1"] }, items: [{ id: "1" }], itemIds: ["1"]
  })];
  const chats = [thread("a", "Review", 7, messages)];
  const values = new Map([["assistant/threads/v1", JSON.stringify(chats)]]);
  const kv = { getString: key => values.get(key), set: (key, value) => values.set(key, value), remove: key => values.delete(key) };
  const recovered = loadThreads(kv, "desktop-1", true);
  assert.equal(recovered[0].title, "Review");
  assert.equal(recovered[0].messages[1].text, "preview");
  assert.deepEqual(recovered[0].messages[1].itemIds, []);
  assert.equal(recovered[0].messages[1].proposal, undefined);
  assert.equal(recovered[0].messages[1].items, undefined);
  assert.equal(values.has("assistant/threads/v1"), false);
  assert.equal(loadThreads(kv, "desktop-2", true)[0].messages.length, 0);
  saveThreads(kv, "desktop-1", chats, "a");
  assert.deepEqual(loadThreads(kv, "desktop-1"), chats);
  assert.equal(loadThreads(kv, null)[0].messages.length, 0);
  assert.equal(loadThreads(kv, "sample")[0].messages.length, 0);
  saveThreads(kv, "sample", chats, "a");
  assert.equal(loadThreads(kv, "sample")[0].messages[1].proposal, undefined);
  assert.deepEqual(loadThreads(kv, "desktop-1"), chats);
});

test("a proposal completing after a chat switch updates its fork and leaves unrelated chats alone", () => {
  const proposal = msg("assistant", "preview", { proposal: { id: "p", status: "proposed" } });
  const original = thread("a", "First", 1, [proposal]);
  const fork = thread("b", "Fork", 2, [proposal]);
  const third = thread("c", "Current", 3, [msg("user", "unrelated")]);
  const updated = withProposalStatus([third, fork, original], "p", "applied");
  assert.equal(updated[0], third);
  assert.equal(updated[1].messages[0].proposal.status, "applied");
  assert.equal(updated[2].messages[0].proposal.status, "applied");
  assert.equal(proposal.proposal.status, "proposed");
  assert.equal(withProposalStatus(updated, "p", "undone")[1].messages[0].proposal.status, "undone");
});

test("store: deleting another chat does not cancel the active reply, and renames persist", () => {
  const store = file("../src/ui/store.tsx");
  const remove = store.slice(store.indexOf("deleteAssistantThread: threadId"), store.indexOf("restoreAssistantThread: ("));
  assert.match(remove, /if \(activeThreadIdRef\.current === threadId\) \{\s*leaveChat\(\);/);
  const rename = store.slice(store.indexOf("renameAssistantThread: (threadId"), store.indexOf("deleteAssistantThread: threadId"));
  assert.match(rename, /saveAssistantThreads\(next, activeThreadIdRef\.current\)/);
});

test("Undo of a deleted chat only reopens it while the user is still in the untouched replacement", () => {
  const store = file("../src/ui/store.tsx");
  const restore = store.slice(store.indexOf("restoreAssistantThread: ("), store.indexOf("forkAssistantThread: messageId"));
  assert.match(restore, /deleteFallback\.current/);
  assert.match(restore, /!activity\.busy\(chatLibrary\.current\)/);
  assert.match(restore, /activeThreadIdRef\.current === fallback\.id/);
  assert.match(restore, /\.messages === fallback\.messages/);
});

test("rename saves on Return and the Chats surfaces have spoken names", () => {
  const list = file("../src/ui/screens/ThreadList.tsx");
  assert.match(list, /onSubmit=\{\(\) => onFinish\(draft\)\}/);
  assert.match(list, /label=\{t\("assistant\.more_for_chat", \{ title \}\)\}/);
  assert.match(list, /modal/);
  assert.match(file("../src/ui/screens/AssistantScreen.tsx"), /t\("assistant\.chats_current", \{ title: threadTitle\(currentThread\) \}\)/);
});

test("peek and the viewer's rate/tags panel close with the other transient surfaces", () => {
  assert.match(file("../src/ui/screens/Grid.tsx"), /useDismissOnNavigate\(\(\)=>setPeek\(null\)\)/);
  assert.match(file("../src/ui/screens/ViewerScreen.tsx"), /useDismissOnNavigate\(\(\) => setPanel\(null\)\)/);
});

test("the viewer sizes its Info inset from the content rect, not the full-bleed window", () => {
  const viewer = file("../src/ui/screens/ViewerScreen.tsx");
  assert.match(viewer, /inspectorWidth\(frame\.contentW\)/);
  assert.match(viewer, /overflow: "hidden" \}\}>\s*<View ref=\{backdropRef\}/);
  assert.match(file("../src/ui/chrome/AppFrame.tsx"), /contentW: layout\.rect\.w/);
});

test("filter popovers anchor under their chip", () => {
  const wall = file("../src/ui/screens/WallChrome.tsx");
  assert.doesNotMatch(wall, /let pickerAnchor/);
  assert.match(wall, /onOpenPicker.*anchor: frame/);
  assert.match(wall, /const anchor = picker\?\.anchor/);
  assert.match(wall, /getFrameInWindow\(\)/);
});

const proposal = id => msg("assistant", id, { proposal: { id, status: "proposed" } });
const anchor = msg("user", "start");
function deviceStore() {
  const values = new Map();
  return { durable: true, getString: key => values.get(key), set: (key, v) => values.set(key, v) };
}

test("a partial revert persists progress across forks, then retries in reverse Apply order after restart", async () => {
  const kv = deviceStore();
  const messages = [anchor, proposal("a"), proposal("b"), proposal("c")];
  let threads = [thread("original", "Source", 1, messages), thread("child", "Copy", 2, messages)];
  for (const [n, id] of ["b", "c", "a"].entries()) {
    threads = withProposalStatus(threads, id, "applied", { order: n + 1, changeSetId: String(200 + n) });
  }
  saveThreads(kv, "paired", threads, "original", true);
  const calls = [];
  const run = async fail => {
    threads = loadThreads(kv, "paired");
    return revertAfter(threads[0].messages, anchor.id, () => true, async (id, receipt) => {
      calls.push(receipt.changeSetId);
      if (fail && id === "c") throw Error("400 conflict");
      threads = withProposalStatus(threads, id, "undone", receipt);
      saveThreads(kv, "paired", threads, "original", true);
    });
  };
  await assert.rejects(run(true), /400 conflict/);
  assert.deepEqual(calls, ["202", "201"]);
  for (const chat of loadThreads(kv, "paired")) {
    assert.equal(chat.messages.length, 4);
    assert.equal(chat.messages[1].proposal.status, "undone");
    assert.equal(chat.messages[3].applied.changeSetId, "201");
    for (const action of ["delete", "edit", "retry", "revert"]) {
      assert.equal(changeHistory(chat.messages, anchor.id, action), null);
    }
  }
  assert.equal(latestApplied(threads).proposal.id, "c");
  assert.equal(await run(false), true);
  assert.deepEqual(calls, ["202", "201", "201", "200"]);
  assert.deepEqual(changeHistory(threads[0].messages, anchor.id, "revert"), [anchor]);
  assert.equal(threads[1].messages.some(outstanding), false);
});

test("unconfirmed and legacy cards stop revert before even a newer undo and resist eviction", async () => {
  const applied = { ...proposal("new"), applied: { order: 5, changeSetId: "500" }, proposal: { id: "new", status: "applied" } };
  const legacy = { ...proposal("old"), proposal: { id: "old", status: "applied" } };
  const pending = { ...proposal("lost"), applying: true };
  for (const unsafe of [pending, legacy]) {
    await assert.rejects(revertAfter([anchor, unsafe, applied], anchor.id, () => true, assert.fail), /unconfirmed|Missing undo/);
  }
  const kv = deviceStore();
  const chats = Array.from({ length: 51 }, (_, i) => thread(String(i), "Protected", i, [i % 2 ? pending : legacy]));
  saveThreads(kv, "desktop", [...chats, thread("open", "Old", -1), thread("recent", "New", 99)], "open", true);
  const cold = loadThreads(kv, "desktop");
  assert.equal(cold.length, 52);
  assert.equal(cold.at(-1).id, "open");
  assert.equal(loadThreads(kv, "other")[0].messages.length, 0);
  assert.equal(withProposalStatus(cold, "lost", "dismissed")[1].messages[0].applying, true);
  saveThreads(kv, "sample", chats, null, true);
  assert.ok(loadThreads(kv, "sample").every(t => !t.messages.some(outstanding)));
});

test("only verified persistent writes may authorize a paired Apply", () => {
  const pending = withProposalStatus([thread("x", "Chat", 0, [proposal("p")])], "p", "applying");
  assert.throws(() => saveThreads(storage, "desktop", pending, "x", true), /storage/);
  assert.throws(() => saveThreads({ ...deviceStore(), set() {} }, "desktop", pending, "x", true), /verify/);
  const kv = deviceStore();
  saveThreads(kv, "desktop", pending, "x", true);
  assert.equal(loadThreads(kv, "desktop")[0].messages[0].applying, true);
  const receipt = { order: 3, changeSetId: "33" };
  const confirmed = withProposalStatus(pending, "p", "applied", receipt);
  const stale = withProposalStatus(confirmed, "p", "undone", { order: 2, changeSetId: "22" });
  assert.deepEqual(latestApplied(stale).applied, receipt);
});

test("navigation cannot unlock a pending library write or truncate a different chat", async () => {
  const activity = assistantActivity();
  const finishReply = activity.start("paired", false);
  activity.leave();
  const finishWrite = activity.start("paired", true);
  activity.leave();
  finishReply();
  assert.equal(activity.start("paired", true), null);
  assert.equal(activity.start("paired", false), null);
  const other = activity.start("different", true);
  finishWrite();
  assert.ok(activity.busy("different"));
  other();
  assert.equal(activity.busy("paired"), false);
  const receipts = [1, 2].map(order => ({
    ...proposal(String(order)), proposal: { id: String(order), status: "applied" }, applied: { order, changeSetId: "undo" + order },
  }));
  const calls = [];
  assert.equal(await revertAfter([anchor, ...receipts], anchor.id, () => !calls.length, async id => { calls.push(id); }), false);
  assert.deepEqual(calls, ["2"]);
});

test("the store guards stale taps, checks skipped rows and verifies the cut before reporting success", () => {
  const source = file("../src/ui/store.tsx");
  assert.match(source, /markProposal\(id, "applying"\);\s*try \{\s*changeId = await s.client.applyChangeSet/);
  assert.match(source, /undoChangeSet\(receipt.changeSetId\);\s*if \(skipped\) throw/);
  assert.match(source, /m\.proposal\.status === "proposed" \|\| outstanding\(m\)\)\) retained\.add/);
  assert.match(source, /thread.messages.some\(outstanding\)\) return false/);
  assert.match(source, /setMessages\(next, true\);\s*committed = true/);
  const screen = file("../src/ui/screens/AssistantScreen.tsx");
  assert.match(screen, /ok \? t\("assistant\.reverted"\) : t\("assistant\.revert_incomplete"\)/);
  assert.match(screen, /if \(!store.deleteAssistantThread\(thread.id\)\).*return;[\s\S]*showUndo/);
});
