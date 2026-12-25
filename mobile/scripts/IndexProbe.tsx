// In a disposable simulator build only, copy this file over src/App.tsx.
// Uses a dedicated synthetic library. Only the result pages need MMKV bodies.
// A failed FTS setup or JS scan fallback must never produce a passing measurement.
import {useEffect, useState} from "react";
import {View} from "nitro-ui-renderer";
import {probes,workload} from "../scripts/index-workload.ts";
import {Label,css,useTheme} from "../src/ui/kit.tsx";
import {catalog} from "../src/ui/nativeBridge.ts";
import {searchCatalog} from "../src/ui/catalog.ts";
import {OfflineLibrary} from "../src/ui/offline.ts";
import {storage} from "../src/ui/storage.ts";
import {DEMO_ITEMS} from "../src/ui/demo.ts";

async function run(log:(s:string)=>void) {
  const server="https://benchmark.invalid";
  const ready=await catalog(server,[["SELECT name FROM sqlite_master WHERE name='revision'"]]);
  if (!ready) throw Error("Native catalog unavailable");
  if (!ready.length) await catalog(server,workload(1_500_000));
  const counts=await catalog(server,[["SELECT count(*) FROM media"]]);
  if (counts?.[0]!=="1500000") throw Error("Incomplete index");
  const library=new OfflineLibrary(server);
  log("1,500,000 records  ·  54,000 folders  ·  12,000 tags");
  log("Query     /     rows     /     first ID lookup     /     first hydrated     /     median hydrated");
  for(const [label,options] of probes) {
    const start=Date.now();
    const ids=await searchCatalog(options,600,0,false,undefined,stmt=>catalog(server,[stmt]));
    const lookup=Date.now()-start;
    if(!ids?.length)throw Error("No matches for "+label);
    for(const id of ids) {
      const i=Number(id.slice(1));
      storage.set("suzaku/1/"+encodeURIComponent(server)+"/item/"+id,JSON.stringify({
        ...DEMO_ITEMS[0], id, name:(i%12000===6839?"青井 ":"")+"series "+i%12000+" frame "+i, tags:["t"+i%12000],
        ext:"jpg", folders:["p"+i%54000], width:480,height:640, seen:i%5===0,
        createdAt:1760000000000-i*3000,star:i%6,trashed:false,
      }));
    }
    const times=[];
    for(let i=0;i<11;i++) {
      const then=Date.now();
      const results=await library.searchAsync(options,600);
      times.push(Date.now()-then);
      if(results.length!==ids.length)throw Error("Hydration mismatch for "+label+" "+results.length);
    }
    const first=times[0];
    log([label,ids.length,lookup+" ms",first+" ms",times.sort((a,b)=>a-b)[5]+" ms"].join("     /     "));
  }
  log("Finished");
}

export function App() {
  const [lines,setLines]=useState(["Suzaku   /   Offline search benchmark"]);
  const {palette}=useTheme();
  useEffect(()=>{
    const log=(text:string)=>setLines(old=>[...old,text]);
    void run(log).catch(e=>log(String(e)));
  },[]);
  return <View layout={{padding:44,flex:1}} style={{background:css(palette.bg)}}>
    {lines.map((text,i)=><Label key={i} role="body" color={palette.text} marginTop={16}>{text}</Label>)}
  </View>;
}
