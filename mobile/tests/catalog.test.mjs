import { DatabaseSync } from "node:sqlite";
import assert from "node:assert/strict";
import test from "node:test";
import { schema, updateCatalog, selectCatalog, searchCatalog, monthKeys } from "../src/ui/catalog.ts";
import { DEMO_ITEMS, DEMO_FOLDERS } from "../src/ui/demo.ts";
import { compileSearch } from "../src/ui/search.ts";
import { browseItems } from "../src/ui/logic.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { OfflineLibrary, loadFolderPage } from "../src/ui/offline.ts";
import { workload } from "../scripts/index-workload.ts";

function run(db, batch) {
  const result = [];
  db.exec("BEGIN");
  try {
    for (const [sql,rows=[[]]] of batch) {
      const s = db.prepare(sql);
      for (const values of rows) for (const row of s.all(...values)) result.push(String(Object.values(row)[0]));
    }
    db.exec("COMMIT");
    return result;
  } catch (e) { db.exec("ROLLBACK"); throw e; }
}
test("the mobile performance fixture populates the current catalog schema", t => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  run(db, workload(120));
  assert.deepEqual(run(db, [selectCatalog({ folderId: "p120", orientation: "portrait" }, 10)]), ["a120"]);
  assert.deepEqual(run(db, [selectCatalog(compileSearch('"frame 120"', []).options, 10)]), ["a120"]);
});

test("SQLite and the expression matcher agree across structured, substring, short and quoted searches", t => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  run(db,schema);
  run(db,updateCatalog(DEMO_ITEMS.map(i=>[i.id,i]),1));
  for (const query of ["","blue","ar","kind:image ext:jpg","rating:4 -#reference","is:favorite","shape:portrait","shape:square","is:untagged","folder:Photography","folder:missing","after:2000-01-01","last:7d","before:2000-01-01","tag:\"motion clips\"","is:unseen","is:unsorted","is:favorite sort:rating","a*b","\":'\""]) {
    const {options} = compileSearch(query,DEMO_FOLDERS);
    const ids = run(db,[selectCatalog(options,600)]);
    assert.deepEqual(ids,browseItems(DEMO_ITEMS,options).slice(0,600).map(i=>i.id),query);
  }
  run(db,updateCatalog([[DEMO_ITEMS[0].id,null]],2));
  assert.equal(run(db,[selectCatalog({},600)]).length,DEMO_ITEMS.length-1);
  assert.deepEqual(run(db,[["SELECT value FROM revision"]]),["2"]);
});
test("indexed folder paging, edits, trash and a cold start from the stored library", async t => {
  const db = new DatabaseSync(":memory:");
  t.after(() => { setNativeModuleForTests(undefined); db.close(); });
  let reads = 0;
  setNativeModuleForTests({catalog: async (_,request) => {
    const batch = JSON.parse(request);
    if(batch.some(([sql])=>sql.startsWith("SELECT id FROM media"))) reads++;
    return JSON.stringify(run(db,batch));
  }});
  const lib = new OfflineLibrary("https://catalog.test");
  lib.setFolders(DEMO_FOLDERS);
  lib.upsert(DEMO_ITEMS);
  const page = await loadFolderPage(lib,null,DEMO_ITEMS[0].folders[0],{includeSubfolders:false,offset:1,limit:2});
  assert.equal(page.items[0].id,DEMO_ITEMS[1].id);
  assert.ok(page.hasMore);
  lib.enqueueEdit(DEMO_ITEMS[0].id,{trash:true});
  assert.equal((await lib.trashedItemsAsync())[0].id, DEMO_ITEMS[0].id);
  lib.enqueueEdit(DEMO_ITEMS[1].id,{tags:["Queued"]});
  assert.equal((await lib.searchAsync({tags:["queued"]}))[0].id,DEMO_ITEMS[1].id);
  // Bodies, derived rows and queued edits all come back from SQLite.
  await lib.indexed;
  const cold = new OfflineLibrary("https://catalog.test");
  assert.equal((await cold.searchAsync({},1))[0].id,DEMO_ITEMS[1].id);
  assert.equal(reads,5, "four reads, and the cold start keeping its newest page");
});

test("common words use the newest page and partial pages fall back to complete FTS results", async t => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  run(db, schema);
  const items = Array.from({length: 3075}, (_, index) => ({
    ...DEMO_ITEMS[0], id: String(index), createdAt: 1000000000000 + index,
    name: (index < 2 ? "Archive 6839" : "Studio 6839") + " frame " + index,
  }));
  run(db, updateCatalog(items.map(item => [item.id, item]), 1));
  for (const [query, calls] of [["Studio", 1], ["Archive 6839", 2], ["series 6839", 2], ["studio sort:oldest", 1]]) {
    const {options} = compileSearch(query, []);
    let attempts = 0;
    const ids = await searchCatalog(options, 10, 0, false, undefined, async statement => {
      attempts++;
      return run(db, [statement]);
    });
    assert.deepEqual(ids, browseItems(items, options).slice(0, 10).map(item => item.id), query);
    assert.equal(attempts, calls, query);
  }
});

test("cached library identity and visible file count survive a relaunch per desktop", () => {
  const origin = "https://visible.test";
  new OfflineLibrary(origin).setSummary({name:"Studio",totalItems:6993});
  assert.deepEqual(new OfflineLibrary(origin).summary, {name:"Studio",totalItems:6993});
  assert.equal(new OfflineLibrary("https://unrelated.test").summary,null);
});

test("month navigation skips gaps and trashed dates and pages beyond the memory window", t => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  run(db, schema);
  const december = new Date(2025, 11, 31, 23, 59, 59).getTime();
  const january = new Date(2026, 0, 1).getTime();
  const first = new Date(2008, 6, 2).getTime();
  const records = [first, december-1, december, january, ...Array.from({length:4500}, (_,i) => january+1+i), new Date(2027,0,1).getTime()];
  const items = records.map((createdAt,i) => ({...DEMO_ITEMS[0], id:String(i), createdAt, trashed:i===records.length-1}));
  run(db, updateCatalog(items.map(item=>[item.id,item]),1));
  assert.deepEqual(run(db,[monthKeys]), [january+4500, december, first].map(String));
  for (const sort of ["newest","oldest"]) {
    const options = {sort,archiveMonth:december};
    assert.deepEqual(run(db,[selectCatalog(options,5)]), browseItems(items,options).slice(0,5).map(i=>i.id));
  }
  assert.deepEqual(run(db,[selectCatalog({sort:"newest"},4,4500)]), ["3","2","1","0"]);
});

test("short CJK names use postings and queued edits don't expand deep offsets",async t=>{
  const db = new DatabaseSync(":memory:");
  t.after(()=>{setNativeModuleForTests(undefined);db.close();});
  let plan;
  setNativeModuleForTests({catalog:async(_,request)=>{
    const batch=JSON.parse(request);
    for(const stmt of batch) if(stmt[0].startsWith("SELECT id FROM media"))plan=stmt;
    return JSON.stringify(run(db,batch));
  }});
  const lib = new OfflineLibrary("https://short.test");
  lib.upsert(Array.from({length:150},(_,i)=>({...DEMO_ITEMS[0],id:String(i),name:"Model 青井 "+i})));
  const {options}=compileSearch("青井 sort:name",[]);
  lib.enqueueEdit("0",{seen:true});
  assert.equal((await lib.indexedPage(options,5,123,()=>true)).length,5);
  assert.match(plan[0],/words MATCH/);
  assert.deepEqual(plan[1][0].slice(-2),[5,123]);
  lib.discard(lib.queue[0].key);
  await lib.indexedPage(options,5,0,()=>true);
  assert.equal(db.prepare("SELECT count(*) n FROM dirty").get().n,0);
});

test("a failed page write keeps its checkpoint, reads fall back to memory, and a rebuild recovers",async t=>{
  const db = new DatabaseSync(":memory:");
  t.after(()=>{setNativeModuleForTests(undefined);db.close();});
  let fail=false;
  setNativeModuleForTests({catalog:async(_,request)=>{
    const batch=JSON.parse(request);
    if(fail && batch.some(([s])=>s.startsWith("INSERT INTO media"))) {fail=false;throw Error("disk full");}
    return JSON.stringify(run(db,batch));
  }});
  const lib=new OfflineLibrary("https://recover.test");
  await lib.rebuild();
  fail=true;
  const delta={items:Array.from({length:5200},(_,i)=>({...DEMO_ITEMS[0],id:String(i)})),deletedIds:[],nextSince:9,nextAfterId:1,serverEpoch:1,hasMore:false};
  await assert.rejects(lib.sync({syncDelta:async()=>delta}),/Could not save/);
  assert.match(lib.indexStatus,/limited/);
  assert.equal(lib.lastSyncedAt,0,"the checkpoint stays with the page that failed");
  assert.equal(db.prepare("SELECT count(*) n FROM item").get().n,0,"bodies and derived rows fail together");
  // While SQLite is unavailable, reads see the bodies in memory.
  lib.upsert([{...DEMO_ITEMS[0],id:"shown"}]);
  assert.deepEqual((await lib.searchAsync({},5)).map(i=>i.id),["shown"]);
  assert.equal(await lib.rebuild(),true);
  assert.equal(lib.indexStatus,"");
  await lib.sync({syncDelta:async(since)=>{assert.equal(since,undefined);return delta;}});
  assert.equal(lib.count,5200);
  assert.equal((await lib.indexedPage({},5,5000,()=>true)).length,5);
});

test("repeated index failures back off and stop until manual recovery",async t=>{
  const {OfflineLibrary} = await import("../src/ui/offline.ts");
  const {setNativeModuleForTests} = await import("../src/ui/nativeBridge.ts");
  t.after(()=>setNativeModuleForTests(undefined));
  let attempts=0;
  setNativeModuleForTests({catalog:async()=>{attempts++; throw Error("full");}});
  const lib=new OfflineLibrary("https://full.test");
  await lib.indexed;
  for (const delay of [5000,10000,20000,40000,80000]) {
    assert.ok(Math.abs(lib.retryAfter-Date.now()-delay)<1000);
    lib.retryIndex();
    assert.equal(attempts,lib.failures);
    lib.retryAfter=Date.now()-1;
    lib.retryIndex();
    await lib.indexed;
  }
  lib.retryIndex();
  assert.equal(attempts,6);
  assert.match(lib.indexStatus,/Free up space/);
});
