// Loopback test desktop for sustained initial sync. Generate only the page requested,
// including 125 searchable 青井 titles and 12,000 distinct tags. No library files.
import {createServer} from "node:http";
import {readFileSync} from "node:fs";
import {SAMPLE_ART, SAMPLE_ITEMS, SAMPLE_FOLDERS} from "../src/ui/sample.ts";

const total = 1_500_000;
const roots = SAMPLE_FOLDERS.filter(f => !f.parentId);
const sets = 54_000 - roots.length;
const base = Math.floor(Date.now()/86400000)*86400000;
const pictures = SAMPLE_ITEMS.slice(0, 24);
const cover = i => pictures[(i + Math.floor(i/12000)) % pictures.length];
const id = i => "a" + i;
const folder = i => "f" + (i % sets);
const folders = roots.map((f,i) => ({...f, coverItemId:id(i), childCount:0, recursiveItemCount:0}));
for (let i=0; i<sets; i++) {
  const root = folders[i%roots.length];
  const count = Math.floor((total-1-i)/sets)+1;
  root.childCount++;
  root.recursiveItemCount += count;
  folders.push({id:folder(i), name:"Collection "+String(i+1).padStart(5,"0"), parentId:root.id,
    itemCount:count, recursiveItemCount:count, coverItemId:id(i), modifiedAt:base-i*3000});
}
const info = JSON.stringify({status:"success", data:{discoveryName:"Studio archive", totalItems:total,
  totalTags:12000, mobileDirectory:true, mobileSearchVersion:2, folders}});
function record(i) {
  const {size,width,height} = cover(i);
  return {id:id(i), name:(i%12000===6839?"青井 · ":"")+"Frame "+(i+1), ext:"jpg",kind:"image",width,height,size,
    folders:[folder(i)], tags:["Series "+(i%12000)], createdAt:base-i*3000,modifiedAt:base-i*3000, star:i%6,seen:i%5===0};
}
const posters = pictures.map(({id})=>{
  const name = SAMPLE_ART.get(id).replace(/[A-Z]/g,m=>"_"+m.toLowerCase());
  return readFileSync(new URL("../src/assets/demo/"+name+".jpg", import.meta.url));
});
let offline = false;
process.on("SIGUSR1",()=>{offline=!offline; console.log(offline?"offline":"online");});
createServer((req,res)=>{
  if(offline){res.destroy();return;}
  const {pathname,searchParams:p}=new URL(req.url,"http://localhost");
  const number=k=>Math.min(total, Math.max(0, Math.floor(Number(p.get(k))) || 0));
  const limit=Math.min(4096,number("limit") || 120);
  const offset=number("offset");
  const i=Number(p.get("id")?.slice(1));
  res.setHeader("Content-Type","application/json");
  const send=data=>res.end(JSON.stringify({status:"success",data}));
  switch(pathname){
    case "/health":return res.end(JSON.stringify({ok:true,service:"suzakud",version:"fixture",epoch:1}));
    case "/api/library/info":return res.end(info);
    case "/api/item/list":{
      const cjk=["dsl","keyword"].some(k=>p.get(k)?.includes("青井"));
      const start=cjk?6839:0,step=cjk?12000:1;
      const page=[];
      for(let j=start+offset*step; j<total && page.length<limit; j+=step)page.push(record(j));
      return send(page);
    }
    case "/api/sync/delta":{
      const start=number("since"),end=Math.min(total,start+limit);
      const items=Array.from({length:end-start},(_,j)=>record(start+j));
      if(end%25000===0)console.log(new Date().toISOString(),end);
      return send({items,deletedIds:[],nextSince:end,nextAfterId:end,serverEpoch:1,hasMore:end<total});
    }
    case "/api/item/info": if(Number.isSafeInteger(i)&&i>=0&&i<total)return send(record(i));break;
    case "/api/item/thumbnail":case "/api/item/original":
      if(Number.isSafeInteger(i)&&i>=0&&i<total){
        res.setHeader("Content-Type","image/jpeg");
        return res.end(posters[(i+Math.floor(i/12000))%pictures.length]);
      }
  }
  res.statusCode=404;res.end(JSON.stringify({status:"error",error:"Read-only test archive."}));
}).listen(47964,"127.0.0.1",()=>console.log("Test archive ready",process.pid));
