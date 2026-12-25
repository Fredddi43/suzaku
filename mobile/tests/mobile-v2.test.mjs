import test from "node:test";
import assert from "node:assert/strict";
import { compileSearch, savedQueries } from "../src/ui/search.ts";
import { browseItems, columnsAfterPinch } from "../src/ui/logic.ts";
import { normalizeLibraryInfo } from "../src/ui/protocol.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { DEMO_ITEMS, DEMO_FOLDERS } from "../src/ui/demo.ts";

const search = (q, filters = {}, items = DEMO_ITEMS) =>
  browseItems(items, { ...filters, ...compileSearch(q, DEMO_FOLDERS).options });

test("desktop expressions combine free text, nested folders, quoted names and excluded tags", () => {
  assert.deepEqual(search('folder:"Field Notes" #Photography -tag:reference "blue hour"').map(i => i.name), ["Blue hour"]);
  assert.equal(search("folder:Photography").length, 6);
  assert.equal(search("folder:missing").length, 0);
  assert.equal(search('tag:"3d art" -#study').length, 3);
  assert.equal(search("tag:study #reference").length, 0);
});

test("extension and kind alternatives intersect visual filters and strict rating bounds", () => {
  const result = search("EXT:.JPG ext:webp kind:image kind:gif rating:>1 rating:<5 sort:rating", { minRating: 3 });
  assert.ok(result.length);
  assert.ok(result.every((item, i) => ["jpg", "webp"].includes(item.ext) && item.star >= 3 && item.star <= 4 && (i === 0 || item.star <= result[i-1].star)));
  assert.equal(search("rating:=2").length, 6);
  assert.equal(search("is:favorite").length, 7);
  assert.equal(search("fav:yes fav:no").length, 36);
  assert.equal(search("kind:video is:unseen").length, 2);
  assert.equal(search("is:untagged").length, 6);
  assert.equal(search("is:unsorted", {}, [{...DEMO_ITEMS[0], folders: []}]).length, 1);
  assert.equal(search("shape:square").length, 12);
});

test("date ranges use local midnight, an exclusive end, and reject invalid calendar dates", () => {
  const midnight = new Date(2026, 2, 8).getTime();
  const times = [midnight - 1, midnight, new Date(2026, 2, 9).getTime()];
  const items = times.map((createdAt, i) => ({...DEMO_ITEMS[i], createdAt}));
  assert.deepEqual(search("after:2026-03-08 before:2026-03-09", {}, items), [items[1]]);
  assert.equal(compileSearch("before:2026-02-29", []).keyword, "before:2026-02-29");
  assert.equal(browseItems(items, compileSearch("last:7d", [], midnight + 7 * 86400000).options).length, 2);
});

test("only residual words go to the desktop keyword endpoint", () => {
  assert.equal(compileSearch('rating:>=3 "salt marsh" #study sort:oldest', []).keyword, "salt marsh");
  assert.equal(compileSearch("rating:9 foo:bar 16:9 rating:>5", []).keyword, "rating:9 foo:bar 16:9 rating:>5");
  assert.equal(compileSearch("is:unseen ext:png", []).keyword, "");
});

test("saved searches ignore malformed data", () => {
  assert.deepEqual(savedQueries("{"), []);
  assert.deepEqual(savedQueries('[null,3,"","is:fav"]'), ["is:fav"]);
});

test("pinch density respects gesture threshold and preference limits", () => {
  assert.deepEqual([0, 0.5, 0.97, 1, 1.18, 1.3, Infinity].map(scale => columnsAfterPinch(3, scale)), [3,4,3,3,3,2,3]);
  assert.equal(columnsAfterPinch(5, 0.5), 5);
  assert.equal(columnsAfterPinch(2, 1.5), 2);
});

test("tag group membership survives a cold start, stays library scoped and rejects invalid colors", () => {
  const kv = new Map();
  kv.getString = key => kv.get(key);
  kv.remove = key => kv.delete(key);
  const lib = new OfflineLibrary("https://one", kv);
  const info = normalizeLibraryInfo({tagGroups: [{name:"Style", color:"oops", tags:["cinematic"]}, {name:"Old format"}]});
  lib.setTagGroups(info.tagGroups);
  assert.deepEqual(new OfflineLibrary("https://one", kv).tagGroups, [{name:"Style", color:"#888888", tags:["cinematic"]}]);
  assert.deepEqual(new OfflineLibrary("https://two", kv).tagGroups, []);
});

test("demo videos ship with matching sizes and posters for offline playback", async () => {
  const { readFile } = await import("node:fs/promises");
  const clips = DEMO_ITEMS.filter(i => i.kind === "video");
  assert.equal(clips.length, 6);
  for (const [index, clip] of clips.entries()) {
    const movie = await readFile(new URL(`../ios/NitroUI/study-${index}.mp4`, import.meta.url));
    const poster = await readFile(new URL(`../src/assets/demo/study-${index}.jpg`, import.meta.url));
    assert.equal(movie.length, clip.size);
    assert.equal(movie.toString("ascii", 4, 8), "ftyp");
    assert.equal(poster.readUInt16BE(0), 0xffd8);
  }
});

test("shared copies require a separate removal and failed reads preserve the copy", async t => {
  const { setNativeModuleForTests, sharedFiles, readSharedFile, removeSharedFile } = await import("../src/ui/nativeBridge.ts");
  t.after(() => setNativeModuleForTests(undefined));
  const removed = [];
  const file = { filename: "Study.pdf", mimeType: "application/pdf", sizeBytes: 1, base64Data: "YQ==" };
  setNativeModuleForTests({
    sharedFiles: async () => JSON.stringify([file.filename, null, 42]),
    readSharedFile: async name => name === file.filename ? JSON.stringify(file) : "invalid",
    removeSharedFile: async name => { removed.push(name); return true; },
  });
  assert.deepEqual(await sharedFiles(), [file.filename]);
  await assert.rejects(readSharedFile("bad"), /Could not read/);
  assert.deepEqual(await readSharedFile(file.filename), file);
  assert.deepEqual(removed, []);
  assert.equal(await removeSharedFile(file.filename), true);
  assert.deepEqual(removed, [file.filename]);
});

test("calendar and shape operators reject invalid values just like the desktop", () => {
  for (const token of ["shape:wide", "after:2026-02-29", "last:0d", "last:10000d", "before:2026-2-10"]) {
    assert.equal(compileSearch(token, []).keyword, token);
  }
  assert.equal(compileSearch("sort:name sort:rating", []).keyword, "sort:rating");
  const stats = normalizeLibraryInfo({tagGroups:[{name:"Empty",tags:[]}]});
  assert.equal(stats.tagGroups.length, stats.tagGroupCount);
});

test("search negotiates legacy keywords, local calendar boundaries and deep offsets", async()=>{
  const {desktopQuery}=await import("../src/ui/search.ts");
  const {itemListUrl}=await import("../src/ui/protocol.ts");
  const input="青井 #red after:2026-03-01 before:2026-04-01";
  assert.deepEqual(desktopQuery(input),{keyword:"青井"});
  const stats=normalizeLibraryInfo({mobileSearchVersion:1,totalTags:12000});
  assert.equal(stats.totalTags,12000);
  const url=new URL(itemListUrl("http://127.0.0.1",{...desktopQuery(input,stats.mobileSearchVersion),offset:1800}));
  assert.equal(url.searchParams.get("offset"),"1800");
  assert.equal(url.searchParams.get("dsl"),input);
  assert.equal(url.searchParams.get("afterMs"),String(new Date(2026,2,1).getTime()));
  assert.equal(url.searchParams.get("beforeMs"),String(new Date(2026,3,1).getTime()));
  assert.ok(search("is:favorited").length);
});

test("cellular policy pauses file tasks without consuming retries",async t=>{
  const bridge=await import("../src/ui/nativeBridge.ts");
  const lib=new OfflineLibrary("https://wifi.invalid");
  t.after(()=>bridge.setNativeModuleForTests(undefined));
  bridge.setNativeModuleForTests({waitingForWifi:()=>true});
  await lib.enqueueUpload({filename:"photo",mimeType:"image/jpeg",dataBase64:"",transferPath:"uploads/12345678-1234-1234-abcd-123456789abc.transfer",sizeBytes:8192});
  lib.enqueueEdit("frame", {star: 3});
  const sent = [];
  await lib.flush({
    uploadItem: async () => assert.fail("called on cellular"),
    updateItem: async (id, edit) => { sent.push([id, edit]); return null; }
  });
  assert.deepEqual(sent, [["frame", {star: 3}]]);
  assert.equal(lib.queue.length,1);
  assert.equal(lib.queue[0].sizeBytes,8192);
  assert.equal(lib.queue[0].attempts,undefined);
});

test("wider panes gain columns", async () => {
  const {responsiveColumns} = await import("../src/ui/gridLayout.ts");
  assert.equal(responsiveColumns(4,538),5);
  assert.equal(responsiveColumns(4,834),6);
});

test("a busy desktop delays the upload without delaying edits or consuming attempts", async () => {
  const {SuzakuApiError} = await import("../src/ui/protocol.ts");
  const lib = new OfflineLibrary("https://busy.invalid");
  const key = await lib.enqueueUpload({filename:"photo.jpg",mimeType:"image/jpeg",dataBase64:"AQ=="});
  lib.enqueueEdit("frame", {star:4});
  let uploads = 0;
  const client = { uploadItem: async () => { uploads++; throw new SuzakuApiError("busy",429); }, updateItem: async()=>null };
  await lib.flush(client);
  await lib.flush(client);
  assert.equal(uploads,1);
  assert.equal(lib.queue.length,1);
  assert.equal(lib.queue[0].busyCount,1);
  assert.equal(lib.queue[0].attempts,undefined);
  assert.ok(lib.queue[0].retryAt > Date.now());
  lib.retry(key);
  await lib.flush(client);
  assert.equal(uploads,2);
});

test("folder actions carry the exact id and reject local-only filters",async()=>{
  const {gridScope}=await import("../src/ui/batch.ts");
  const filters={minRating:4,formats:["png"],tagFilter:{include:["red moon"],exclude:["blue"],rule:"and"}};
  const scope={folderId:"child",recursive:true};
  assert.deepEqual(gridScope(filters,scope,null),{...scope,dsl:'rating:4 ext:png #"red moon" -#blue'});
  assert.equal(gridScope(filters,scope,"red"),undefined);
  filters.tagFilter.rule="or";
  assert.equal(gridScope(filters,scope,null),undefined);
});

test("a rating edit confirms just the changed rows and offers to undo that changeset", async t => {
  const {editMatches,changes,undoChange} = await import("../src/ui/batch.ts");
  const {setNativeModuleForTests} = await import("../src/ui/nativeBridge.ts");
  t.after(() => setNativeModuleForTests(undefined));
  const replies = ["Clear rating"];
  const sheets = [], requests = [], undone = [];
  setNativeModuleForTests({choose: async options => {
    sheets.push(JSON.parse(options));
    return replies.shift();
  }});
  const store={serverUrl:"history",folders:[{id:"albums",name:"Albums"}],
    updateMatching: async request => {
      requests.push(request);
      return {count: 52, changed: 17, changeSetId: request.expected ? "batch-X" : undefined};
    },
    undoBatch: async id => undone.push(id),
  };
  await editMatches(store,{folderId:"albums", recursive:true},undefined,"Clear rating");
  assert.equal(sheets[0].message, "Albums and subfolders\n17 of 52 files will change.");
  assert.equal(sheets.length,1);
  assert.equal(changes("history").length,1);
  assert.equal(changes("other").length,0);
  assert.equal(changes("history",Date.now()+31*86400000).length,0);
  await undoChange(store,changes("history")[0]);
  assert.equal(changes("history").length,0);
  assert.equal(requests.length, 3);
  const [count,preview,commit] = requests;
  assert.equal(count.action, undefined);
  assert.equal(preview.preview, true);
  assert.deepEqual(commit, {...count,action:"rate",stars:0,expected:52,expectedChanges:17});
  assert.deepEqual(undone, ["batch-X"]);
});

test("cancelling Restore All never mutates Trash, even above the local page size", async t => {
  const {editMatches} = await import("../src/ui/batch.ts");
  const {setNativeModuleForTests} = await import("../src/ui/nativeBridge.ts");
  t.after(() => setNativeModuleForTests(undefined));
  const sheets = [], requests = [];
  setNativeModuleForTests({choose: async options => { sheets.push(JSON.parse(options)); return ""; }});
  await editMatches({updateMatching: async request => {
    requests.push(request);
    return {count:725,changed:725};
  }}, {scope:"trash"});
  assert.deepEqual(sheets.map(s=>s.title), ["Restore?"]);
  assert.equal(sheets[0].message,"Trash\n725 of 725 files will change.");
  assert.equal(requests.length, 2);
  assert.equal(requests[1].action, "restore");
  assert.equal(requests[1].preview, true);
  assert.ok(requests.every(r => r.scope === "trash" && r.expected === undefined));
});

test("a top-rated overview describes the result set, not the size of the library", async () => {
  const {demoAssistant} = await import("../src/ui/demo.ts");
  const {reply} = demoAssistant("Top rated overview",DEMO_ITEMS,[],"request");
  assert.match(reply.text,/rated four or five stars/);
  assert.deepEqual(reply.itemIds,DEMO_ITEMS.filter(i=>!i.trashed && i.star>=4).map(i=>i.id));
});
