// The same synthetic directory, tag distribution and searches on Node and iOS.
import {CATALOG_FORMAT, schema, type Statement} from "../src/ui/catalog.ts";
import {compileSearch} from "../src/ui/search.ts";
import type {BrowseOptions} from "../src/ui/logic.ts";

export function workload(rows:number):Statement[] {
  if (!Number.isSafeInteger(rows) || rows < 1) throw Error("Invalid size");
  const body = "(CASE WHEN i%12000=6839 THEN '青井 ' ELSE '' END||'series '||(i%12000)||' frame '||i)";
  const padded = "char(1)||" + Array.from({length:32}, (_,n)=>"substr("+body+","+ (n+1) +",1)||char(1)").join("||");
  return [
    ...schema.filter(([sql]) => !sql.startsWith("CREATE INDEX")),
    [`WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<${rows})
      INSERT INTO media (id,name,body,ext,kind,created,size,rating,fav,seen,trash,shape,shuffled,colors,tagged,filed,
        width,height,duration_ms,modified,rawname,url,notes,digest)
      SELECT 'a'||i,'frame '||i,${padded},'jpg','image',1760000000000-i*3000,1000000+i,i%6,i%9=0,i%5=0,0,
        'portrait',i*7%8000000,'red',1,1,480,640,-1,1760000000000-i*3000,${body},'','','' FROM seq`],
    ["INSERT INTO paths SELECT 'p'||(rowid%54000),id,1-seen,rowid FROM media"],
    ["INSERT INTO tags SELECT 't'||(rowid%12000),id,1-trash FROM media"],
    ...schema.filter(([sql]) => sql.startsWith("CREATE INDEX")),
    ["INSERT INTO revision VALUES(0)"],
    ["INSERT INTO format VALUES("+CATALOG_FORMAT+")"],
  ];
}

export const probes:[string,BrowseOptions][] = [["folder",{folderId:"p120"}]];
for (const q of ["青井","rating:4 sort:rating","#t200","series 6839","series","frame 13125","is:unseen","shape:portrait last:9999d"]) {
  probes.push([q,compileSearch(q,[]).options]);
}
