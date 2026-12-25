import { translate } from "../src/i18n/core.ts";
import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { editMembership, guardInspector, inspectorPatch, registerInspector, inspectorSwatches, similarItems, sourceLink, tagIntent } from "../src/ui/viewer/inspector.ts";
import { editedFields } from "../src/ui/logic.ts";
import { localSimilarity } from "../src/ui/similarity.ts";

test("palette shares normalize desktop ratios without distorting small swatches",()=>{
  const item={palettes:[{color:[255,133,100],ratio:99},{color:[0,0,0],ratio:1}]};
  const [large,small]=inspectorSwatches(item);
  assert.equal(large.hex,"#FF8564");
  assert.equal(large.share,0.99);
  assert.equal(small.share,0.01);
  assert.equal(small.hex,"#000000");
  assert.deepEqual(inspectorSwatches({palettes:item.palettes.map(p=>({...p,ratio:0}))}).map(p=>p.share),[.5,.5]);
});

test("similar ranking preserves order, removes source, duplicate and trash, fallback constrains aspect",()=>{
  assert.deepEqual(similarItems("source",[{id:"b"},{id:"source"},{id:"a"},{id:"b"},{id:"c",trashed:true}]),[{id:"b"},{id:"a"}]);
  const fallback=localSimilarity({width:800,height:400,palettes:[{color:[240,5,5]}]},{omit:"source"});
  assert.deepEqual(fallback.filters,{omit:"source",ratio:{min:1.6,max:2.5}});
  assert.equal(fallback.colorFamily,"red");
});

test("Stay cancels paging and a detached guard cannot remove the next item's protection",async()=>{
  const calls=[];
  const proceed=()=>calls.push("go"), stay=()=>calls.push("stay");
  const off=registerInspector(async()=>false);
  await guardInspector(proceed,stay);
  const offNew=registerInspector(async()=>{calls.push("save");return true;});
  off();
  await guardInspector(proceed,stay);
  offNew();
  await guardInspector(proceed);
  assert.deepEqual(calls,["stay","save","go","go"]);
  assert.deepEqual(editedFields({name:"old",note:"edited",url:""},{name:false,note:true,url:false},
    {name:"changed",annotation:"original",url:"https://example.org"}),{annotation:"edited"});
});

test("tag intent preserves multiword tags and only web links are opened",()=>{
  const intent=tagIntent("New York");
  assert.equal(intent.kind,"openCollection");
  assert.deepEqual(intent.query.tagFilter,{include:["New York"],exclude:[],rule:"and"});
  assert.equal(sourceLink(" https://example.org/a?q=1 "),"https://example.org/a?q=1");
  for (const text of ["javascript:alert(1)","https://","file:///tmp/a","https://wrong host","http://name@example.org"])
    assert.equal(sourceLink(text),undefined);
});

test("route, dock and utility surfaces share the expected actions",()=>{
  const screen = name=>readFileSync(new URL("../src/ui/screens/"+name+".tsx",import.meta.url),"utf8");
  const info=screen("InfoScreen");
  assert.match(info,/export function InspectorBody\(props: InspectorBodyProps\)/);
  assert.match(info,/searchSimilar\(itemId,controller,24\)/);
  assert.match(info,/controller.abort\(\)/);
  for (const [key,label] of Object.entries({
    "info.similar_color_and_shape":"Similar color and shape","inspector.dimensions":"Dimensions","sort.size":"Size","info.extension":"Extension",
    "info.kind":"Kind","info.duration":"Duration","info.imported":"Imported","inspector.modified":"Modified","info.seen":"Seen",
  })) {
    assert.ok(info.includes(`{t("${key}")}`),label);
    assert.equal(translate("en",key),label);
  }
  const assistant=screen("AssistantScreen");
  assert.match(assistant,/label=\{t\("assistant\.reject"\)\}[\s\S]*dismissAssistantProposal\(proposal.id\)/);
  assert.match(assistant,/submitting.current \|\| store.assistantBusy/);
  assert.match(assistant,/multiline value=\{draft\}/);
  const settings=screen("ServerScreen");
  for(const pattern of [
    /Search settings|settings\.search_settings/,
    /Obsidian|settings\.obsidian/,
    /Wide columns|settings\.wide_columns/,
    /Autoplay videos|settings\.autoplay_videos/,
    /Filmstrip|viewer\.filmstrip/,
    /Start muted|settings\.start_muted/,
    /Loop videos|settings\.loop_videos/,
    /Playback speed|viewer\.playback_speed/,
    /Pair another desktop|sync\.pair_another_desktop/,
    /PluginsGroup/,
    /Wi-Fi only|sync\.wifi_only/,
    /settings\.language/,
  ])
    assert.match(settings, pattern);
});

test("one Save combines text and chip edits without reverting changes from sync", () => {
  const item = { name: "old", annotation: "note", url: "", tags: ["favourite", "old"], folders: ["a"] };
  const touched = { name: true, note: true, url: true };
  const text = { name: "  new ", note: "", url: " https://example.org " };
  const tagged = editMembership(text, item, { tags: ["favourite", "new"] });
  const draft = editMembership(tagged, item, { folders: ["b"] });
  const synced = { ...item, tags: [...item.tags, "remote"], folders: ["a", "other"] };
  const patch = inspectorPatch(draft, touched, synced);
  assert.deepEqual(patch, {
    name: "new", annotation: "", url: "https://example.org",
    tags: ["favourite", "remote", "new"], folders: ["other", "b"],
  });
  assert.deepEqual(inspectorPatch(draft, touched, { ...synced, ...patch }), {});
  assert.deepEqual(item.tags, ["favourite", "old"]);
  assert.deepEqual(item.folders, ["a"]);
});

test("chip-only changes enable Save and reversing them leaves a clean draft", () => {
  const item = { name: "A", annotation: "", url: "", tags: ["Blue"], folders: ["1"] };
  const touched = { name: false, note: false, url: false };
  const draft = { name: "A", note: "", url: "" };
  const removed = editMembership(draft, item, { tags: [], folders: [] });
  assert.deepEqual(inspectorPatch(removed, touched, item), { tags: [], folders: [] });
  const restored = editMembership(removed, item, { tags: ["Blue"], folders: ["1"] });
  assert.deepEqual(inspectorPatch(restored, touched, item), {});
  const added = editMembership(draft, item, { tags: ["Blue", "Sky"] });
  assert.deepEqual(inspectorPatch(added, touched, item), { tags: ["Blue", "Sky"] });
  assert.deepEqual(inspectorPatch(added, touched, { ...item, tags: ["Blue", "SKY"] }), {});
});

test("Info edits inline with one guarded Save and keeps rating targets intact", () => {
  const info = readFileSync(new URL("../src/ui/screens/InfoScreen.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(info, /FieldCard|<Group>|setEditing|Edit Details|startEditing|label=(?:"(?:Edit|Done)"|\{t\("(?:viewer\.edit|common\.done)"\)\})/);
  assert.match(info, /dirty \? \(\s*<Tap label=\{t\("common\.save"\)\} onTap=\{save\}/);
  assert.equal(info.match(/label=\{t\("common\.save"\)\}/g)?.length, 1);
  assert.match(info, /closeInspector = \(\) => void guardInspector/);
  assert.match(info, /drafts\.get\(draftKey\)\?\.draft !== draft/);
  assert.match(info, /show\(tr\("info\.could_not_save_draft"\)\)/);
  assert.equal(translate("en", "info.could_not_save_draft"), "Could not save. Your draft is still here.");
  assert.match(info, /inspectorPatch\(draft, touched, current\)[\s\S]*store\.updateItem\(itemId,patch\)/);
  assert.doesNotMatch(info, /store\.addTag|store\.updateItem\(item\.id/);
  assert.match(info, /<Field inset value=\{draft\.name\}/);
  assert.match(info, /<Field inset value=\{draft\.note\}/);
  assert.match(info, /<Field inset address value=\{draft\.url\}/);
  assert.match(info, /sourceLink\(draft\.url\)/);
  assert.match(info, /onTap=\{openSource\}/);
  assert.equal(info.match(/onRemove=\{\(\) => removeTag\(tag\)\}/g)?.length, 2, "grouped and ungrouped tags");
  assert.match(info, /splitRating = width < 340/);
  assert.match(info, /flexDirection: splitRating \? "column" : "row"/);
});

test("inspector Trash leaves a five-second Undo on the focused frame after dismissal", () => {
  const source = path => readFileSync(new URL("../src/" + path + ".tsx", import.meta.url), "utf8");
  const info = source("ui/screens/InfoScreen");
  const frame = source("ui/chrome/AppFrame");
  assert.match(source("App"), /<FrameUndoProvider>\s*<NavigationContainer>[\s\S]*<\/NavigationContainer>\s*<\/FrameUndoProvider>/);
  assert.match(frame, /function FrameUndoProvider[\s\S]*const undo = useUndoToast\(84, isCurrentSession\)/);
  assert.match(frame, /<\/ContentSheet>[\s\S]*\{focused \? undo\.toast : null\}/);
  assert.match(source("ui/kit"), /function useUndoToast[\s\S]*setTimeout\(\(\) => setEntry\(null\), 5000\)/);
  assert.match(info, /const undo = useFrameUndo\(\)/);
  assert.match(info, /guardInspector\(trash\)/);
  assert.match(info, /store\.trashItems\(\[trashedId\]\)[\s\S]*undo\.show\(tr\("info\.moved_to_trash"\), \(\) => store\.restoreItems\(\[trashedId\]\)\)[\s\S]*close\(\)/);
  assert.match(info, /route\.name === "Viewer" && navigation\.canGoBack\(\)/);
  assert.match(info, /trashed \? t\("info\.restore_from_trash_hint"\)/);
  assert.equal(translate("en", "info.restore_from_trash_hint"), "Restore it from Trash in the sidebar.");
  assert.doesNotMatch(info, /Folders screen|undo\.toast/);
});

test("switching profiles cancels frame Undo and rejects a tap queued by the previous session", () => {
  const source = path => readFileSync(new URL("../src/ui/" + path + ".tsx", import.meta.url), "utf8");
  const store = source("store");
  assert.match(store, /const reset = useCallback[\s\S]*?seq\.current\+\+/);
  assert.match(store, /const sessionGeneration = seq\.current;\s*const isCurrentSession = useCallback\(\(\) => seq\.current === sessionGeneration, \[sessionGeneration\]\)/);
  const undo = source("kit").split("export function useUndoToast")[1].split("export function useImporter")[0];
  assert.match(undo, /useLayoutEffect\(\(\) => \{\s*setEntry\(null\);[\s\S]*clearTimeout\(timer\.current\)[\s\S]*\}, \[isCurrent\]\)/);
  assert.match(undo, /onUndo: \(\) => \{ if \(!isCurrent \|\| isCurrent\(\)\) onUndo\(\); \}/);
});

test("favorite state stays accessible without a permanent disc and rating selection follows the panel", () => {
  const source = name => readFileSync(new URL("../src/ui/" + name + ".tsx", import.meta.url), "utf8");
  for (const name of ["chrome/Rail", "chrome/TopBar"]) {
    assert.match(source(name), /hideActiveDisc=\{(?:hovered \|\| )?action\.id === "favourite"\}/);
  }
  const viewer = source("screens/ViewerScreen");
  assert.match(viewer, /active: favourite, tint: favourite \? darkroomPalette\.heart/);
  assert.match(viewer, /active: showRating,\s+tint: item\.star > 0 \? darkroomPalette\.star/);
  const rating = source("screens/RatingScrubber");
  assert.match(rating, /rating === star \? "viewerui\.star_of_five_selected" : "viewerui\.star_of_five"/);
  assert.match(rating, /gestureRecognizerShouldBegin/);
  assert.doesNotMatch(rating, /marginBottom/);
});
