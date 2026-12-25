import assert from "node:assert/strict";
import test from "node:test";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { PhoenixClient, NetworkError } from "../src/ui/api.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { changes, reconcileHistory } from "../src/ui/batch.ts";
import { storage } from "../src/ui/storage.ts";

const transferPath = "uploads/12345678-1234-1234-1234-123456789abc.transfer";
async function upload(t, server) {
  const lib = new OfflineLibrary(server);
  t.after(() => setNativeModuleForTests(undefined));
  await lib.enqueueUpload({ transferPath, filename:"clip.mov", mimeType:"video/quicktime", dataBase64:"", sizeBytes:2**32 });
  return new PhoenixClient(server, "");
}
test("sleep, connection loss and timeout never park a 4 GiB upload, and confirmed offsets reset conflicts across launches", async t => {
  const url="http://localhost:47071";
  const client=await upload(t,url);
  const step=async (transferError,confirmedBytes=0)=>{
    setNativeModuleForTests({uploadFile:async()=>JSON.stringify({transferError,confirmedBytes})});
    await assert.rejects(new OfflineLibrary(url).flush(client), NetworkError);
    const row=new OfflineLibrary(url).queue[0];
    assert.equal(row.error,undefined);
    return row.attempts??0;
  };
  const conflict="Upload offset still changing.";
  assert.equal(await step(conflict),1);
  assert.equal(await step(conflict),2);
  for (const code of [-1001,-1005,-1018,-1020,-1003,-1004,-1009]) {
    assert.equal(await step("Transfer interrupted ("+code+")."),2);
  }
  for(let i=1;i<=3;i++){
    const bytes=i*2**30;
    assert.equal(await step("Transfer interrupted (-1005).",bytes),0);
    assert.equal(await step(conflict,bytes),1);
    assert.equal(await step(conflict,bytes),2);
  }
  assert.equal(await step(conflict,3*2**30+1),0);
});

test("a stalled native session parks immediately with visible recovery instructions",async t=>{
  const url="http://localhost:47072";
  const client=await upload(t,url);
  setNativeModuleForTests({uploadFile:async()=>JSON.stringify({transferError:"Background transfer stalled."})});
  await new OfflineLibrary(url).flush(client);
  assert.match(new OfflineLibrary(url).queue[0].error,/stalled.*Retry/);
});

test("killing a drain keeps its acknowledged pages and preserves a newer desktop rating", async()=>{
  const disk = new Map();
  const kv = data => ({
    set: (key,value) => data.set(key,value),
    getString: key => data.get(key),
    remove: key => data.delete(key),
  });
  const lib=new OfflineLibrary("ratings",kv(disk));
  lib.enqueueEdits(Array.from({length:600},(_,i)=>({id:String(i),update:{star:3}})));
  const desktop=new Map();
  let snapshot;
  const save=async (id,{star})=>{desktop.set(id,star);return null;};
  await lib.flush({updateItem:async(id,update)=>{
    if(id==="512"){
      // Take the durable snapshot before finally runs. The new process sees only this state.
      snapshot=new Map(disk);
      desktop.set("42",5);
      throw new NetworkError("interrupted");
    }
    return save(id,update);
  }}).catch(error=>assert(error instanceof NetworkError));
  const restarted=new OfflineLibrary("ratings",kv(snapshot));
  assert.equal(restarted.queue.length,88);
  await restarted.flush({updateItem:save});
  assert.equal(desktop.get("42"),5);
  assert.equal(desktop.size,600);
});

test("a slow in-flight request cannot prevent the timed checkpoint",async t=>{
  // Replay also checks the clock to yield between batches. Keep that clock
  // in step with the timers even when a loaded CI host deschedules this test.
  t.mock.timers.enable({apis:["Date","setTimeout"], now: 1_800_000_000_000});
  const lib=new OfflineLibrary("timer");
  lib.enqueueEdit("1",{star:1});
  lib.enqueueEdit("2",{star:1});
  await lib.flush({updateItem:async id=>{
    if(id==="2"){
      t.mock.timers.tick(2001);
      assert.deepEqual(new OfflineLibrary("timer").queue.map(e=>e.id),["2"]);
    }
    return null;
  }});
  assert.deepEqual(lib.queue,[]);
});

test("a Retry during replay survives late outcomes and the first eligible edit probes alone",async()=>{
  const lib=new OfflineLibrary("retry");
  const key=lib.enqueueEdit("1",{star:1});
  await lib.flush({updateItem:async()=>{throw Error("rejected");}});
  for (let i=2;i<=6;i++)lib.enqueueEdit(String(i),{star:1});
  const sent=[];
  let retry;
  await lib.flush({updateItem:async id=>{
    sent.push(id);
    if(id==="2"){
      retry=lib.retry(key);
      await Promise.resolve();
      assert.deepEqual(sent,["2"]);
    }
    return null;
  }});
  await retry;
  assert.equal(lib.queue.length,1);
  assert.equal(lib.queue[0].error,undefined);
});

test("a draft cannot claim two matching edits or resurrect imported desktop history",async()=>{
  const at=Date.now();
  storage.set("changes/v1/shared", JSON.stringify([
    {id:"batch-old",scope:"Desktop",label:"Trash",at,changed:7},
    {id:"request-1",scope:"All Files",label:"Trash",at,changed:0,request:{action:"trash",changed:7,startedAt:at}},
  ]));
  const batch={createdAt:at,status:"complete",action:"trash",changed:7,total:7};
  await reconcileHistory("shared",{changeSetHistory:async()=>["batch-1","batch-2"].map(changeSetId=>({...batch,changeSetId}))});
  assert.deepEqual(changes("shared").map(e=>e.id),["request-1"]);
});
