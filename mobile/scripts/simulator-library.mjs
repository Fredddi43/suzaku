// Loopback-only test desktop. Reads only bundled sample media. No pairing secrets or real files.
import {createServer} from "node:http";
import {readFileSync} from "node:fs";
import {SAMPLE_FOLDERS as folders,SAMPLE_ITEMS as items,SAMPLE_TRASH,SAMPLE_ART} from "../src/ui/sample.ts";
import {itemsInFolder} from "../src/ui/logic.ts";
const records=[...items,...SAMPLE_TRASH];
const poster=key=>new URL("../src/assets/demo/"+key.replace(/([A-Z])/g,m=>"_"+m.toLowerCase()).replace(/study(\d)/,"study-$1")+".jpg",import.meta.url);
// Optional interrupted-upload exercise. Keep offsets only, never the user's media.
const resume = process.env.SUZAKU_INTERRUPT_ONCE === "1";
const prefixes = new Map();
let disconnect = resume;
let mode="connected";
process.on("SIGUSR1",()=>{mode=mode==="connected"?"error":mode==="error"?"offline":"connected";console.log(mode);});
const server=createServer(async(req,res)=>{
  const {pathname,searchParams:p}=new URL(req.url,"http://localhost");
  const json=data=>{res.setHeader("Content-Type","application/json");res.end(JSON.stringify(data));};
  const send=data=>json({status:"success",data});
  if(mode==="offline"){res.destroy();return;}
  if(mode==="error"){res.statusCode=503;return json({status:"error",error:"Library is busy. Try again in a moment."});}
  const limit=Number(p.get("limit")||120);
  const offset=Number(p.get("offset")||0);
  switch(pathname){
    case "/health":return json({ok:true,service:"suzakud",version:"fixture",epoch:1});
    case "/api/library/info":return send({name:"Studio archive",folders,totalItems:items.length,mobileSearchVersion:resume ? 2 : undefined,tagGroups:[{name:"Light",tags:["Warm light","Cool light"],color:"#b27216"}]});
    case "/api/folder/list":return send(folders);
    case "/api/item/list":{
      const folder=p.get("folders");
      const result=folder?itemsInFolder(items,folders,folder,p.get("includeSubfolders")==="true"):items;
      return send(result.slice(offset,offset+limit));
    }
    case "/api/sync/delta":{
      const start=Number(p.get("since")||0);
      const page=records.slice(start,start+limit);
      const end=start+page.length;
      console.log("sync",end);
      return send({items:page,deletedIds:[],nextSince:end,nextAfterId:end,serverEpoch:1,hasMore:end<records.length});
    }
    case "/api/item/thumbnail":case "/api/item/original":{
      const key=SAMPLE_ART.get(p.get("id"));
      if(!key)break;
      res.setHeader("Content-Type","image/jpeg");
      return res.end(readFileSync(poster(key)));
    }
    case "/api/item/upload/stream":{
      const id=req.headers["x-suzaku-transfer"];
      const range=req.headers["content-range"] ?? "";
      let bytes=prefixes.get(id) ?? 0;
      if(resume && id && range.startsWith("bytes */")){
        console.log("probe",bytes);
        return send({offset:bytes});
      }
      const part=/^bytes (\d+)-(\d+)\/(\d+)$/.exec(range);
      if(resume && id && (!part || Number(part[1])!==bytes)){
        res.statusCode=409;
        return json({status:"error",error:"Unexpected upload offset"});
      }
      try {
        for await(const chunk of req){
          bytes+=chunk.length;
          if(id && disconnect && bytes>=512*1024){
            disconnect=false;
            prefixes.set(id,bytes);
            console.log("disconnect",bytes);
            req.destroy();
            return;
          }
        }
      } catch { return; }
      if(id && part && bytes<Number(part[3])){
        prefixes.set(id,bytes);
        res.statusCode=202;
        console.log("prefix",bytes);
        return send({offset:bytes});
      }
      prefixes.delete(id);
      console.log("upload",bytes);
      return send({...items[0],id:"received",size:bytes,name:"Phone import"});
    }
  }
  res.statusCode=404;json({status:"error",error:"This operation is unavailable on the test desktop."});
});
server.listen(47963,"127.0.0.1",()=>console.log("Test desktop ready",process.pid));
