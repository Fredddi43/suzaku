import {test} from "node:test";
import assert from "node:assert/strict";
import {folderTotals,level} from "../src/ui/directory.ts";
import {folderCovers} from "../src/ui/logic.ts";
import {SAMPLE_ITEMS as items,SAMPLE_FOLDERS as folders,SAMPLE_MOVIES,SAMPLE_ART} from "../src/ui/sample.ts";

test("sample archive exercises large levels, multiple scripts, real posters and a full selection",()=>{
  const totals = folderTotals(folders,items);
  const roots = level(folders,null,"","Name",totals);
  assert.ok(items.length > 6500);
  assert.equal(roots.reduce((n,f)=>n+f.recursiveItemCount,0),items.length);
  const people = level(folders,roots[0].id,"","Name",totals);
  assert.ok(people.length>=40);
  const sets = level(folders,people[0].id,"","Unseen",totals);
  assert.ok(sets.length>100);
  assert.ok(sets.every((f,i)=>!i || (totals.get(f.id)??0)<=(totals.get(sets[i-1].id)??0)));
  assert.equal(level(folders,roots[0].id,"ATELIER 衣","Name",totals).length,1);
  assert.equal(SAMPLE_MOVIES.size,6);
  assert.ok(items.every(i=>SAMPLE_ART.has(i.id) && i.height>0 && i.width>0 && i.size>0));
  assert.equal(folderCovers([],roots).get(roots.at(-1).id).id,roots.at(-1).coverItemId);
});
test("count unseen once per ancestor, avoid cycles and handle indexed counts",()=>{
  const tree=[{id:"1",parentId:"2"},{id:"2",parentId:"1"}];
  assert.deepEqual([...folderTotals(tree,[{folders:["1","2"]},{folders:["1"],trashed:true}])],[["1",1],["2",1]]);
  assert.equal(folderTotals(tree,[],new Map([["1",22]])).get("2"),22);
});

import {tagToken,editQuery,compileSearch,humanQuery,readSearches} from "../src/ui/search.ts";
test("visual edits preserve phrases, sort and other operators and quote multiword tags",()=>{
  const expression = editQuery('folder:"Aki Matsuda" rating:3 sort:rating',"rating",["rating:4"]);
  assert.equal(expression,'folder:"Aki Matsuda" sort:rating rating:4');
  const withTags = editQuery(expression,"tags",[tagToken("Motion clips"),"-"+tagToken("Warm light")]);
  const c = compileSearch(withTags,folders).options.constraints;
  assert.deepEqual(c.include,["motion clips"]);
  assert.deepEqual(c.exclude,["warm light"]);
  assert.equal(c.min,4);
  assert.equal(humanQuery("last:1d"),"Last day");
  assert.equal(humanQuery("shape:portrait last:7d ext:jpg"),"Portrait · Last 7 days · JPG");
});
test("saved searches migrate from strings and retain color and match-any",()=>{
  const named = {name:"Contact sheets",query:'#a #b',color:"red",any:true};
  assert.deepEqual(readSearches(JSON.stringify([named, null, "is:unseen", {}])),[named,{query:"is:unseen",name:"Unseen",color:null,any:false}]);
});

import {monthSections} from "../src/ui/gridLayout.ts";
import {focalZoom} from "../src/ui/viewerMath.ts";
test("section boundaries preserve viewer indexes in every layout",()=>{
  for(const mode of ["uniform","justified","masonry","list"]){
    const {wall,starts}=monthSections(items,{mode,width:400,columns:3,thumbnailAspect:"square",showFilenames:false,showMetadata:false},true);
    assert.ok(starts.size>10);
    for(const row of wall){
      if(mode==="masonry")for(const cell of row.columns.flat())assert.equal(items[cell.index],cell.item);
      else assert.equal(items[row.start],row.item??row.items[0]);
    }
  }
});
test("pinch preserves focus after panning, stretches beyond limits, and settles",()=>{
  const p={x:60,y:-15},o={x:10,y:5};
  assert.deepEqual(focalZoom(2,1.5,p,o,false),{zoom:3,offset:{x:-15,y:15}});
  assert.equal(focalZoom(8,2,p,o,false).zoom,8);
  assert.ok(focalZoom(1,.8,p,o,false).zoom<1);
  assert.equal(focalZoom(8,2,p,o,true).zoom,8);
  assert.equal(Math.abs(focalZoom(1,.8,p,o,true).offset.y),0);
});
