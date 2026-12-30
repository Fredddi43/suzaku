import {ScrollView,ScrollViewContent,View} from "nitro-ui-renderer";
import {tr,useT} from "../../i18n/index.ts";
import {Label,Tap,Thumb,useTheme,useViewportHeight} from "../kit.tsx";
import {usePhoenix} from "../store.tsx";
import {presentShareSheet} from "../nativeBridge.ts";
import type {PhoenixItem} from "../protocol.ts";
import {useChromePrefs} from "../chrome/ChromeContext.tsx";
import {GlassSurface} from "../chrome/ChromeGlass.tsx";
import {SvgIcon,type IconName} from "../icons.tsx";

export function Peek({item,close,add,width,onNotice}:{item:PhoenixItem;close:()=>void;add:()=>void;width:number;onNotice?:(text:string)=>void}){
  const store=usePhoenix();
  const t=useT();
  const prefs=useChromePrefs();
  const {palette}=useTheme();
  const viewportH=useViewportHeight();
  const height=Math.min(254,Math.max(84,viewportH-500));
  const folder=store.folders.find(f=>item.folders.includes(f.id));
  const share=async()=>{
    const res=await store.shareMediaSource(item);
    if(!res.ok){
      onNotice?.(res.detail || tr(res.errorKey));
      return;
    }
    const ok=await presentShareSheet(res.source.url,res.source.bearerToken,item.name);
    if(!ok) onNotice?.(tr("viewerui.sharing_unavailable"));
  };
  const actions:[IconName,string,()=>void][]=[
    ["grid",t("info.select_item"),()=>store.toggleSelectItem(item.id)],
    ["heart",item.favourite?t("batch.remove_favorite"):t("info.add_favorite"),()=>store.toggleFavourite(item.id)],
    ["folder",t("info.add_to_folder"),add],
  ];
  if(!store.demoMode)actions.push(["share",t("viewer.share"),()=>void share().catch(()=>{})]);
  actions.push(["trash",t("viewer.move_to_trash"),()=>store.trashItems([item.id])]);
  if(folder)actions.push(["chevron-right",t("info.show_in_folder"),()=>prefs.openWorkspaceFolder({folderId:folder.id,name:folder.name},"push")]);
  const maxActionsH=Math.max(110,Math.min(actions.length*44,viewportH-height-160));
  return <View layout={{position:"absolute",left:0,right:0,top:0,bottom:0,alignItems:"center",justifyContent:"center"}}>
    <Tap label={t("info.close_preview")} onTap={close} layout={{position:"absolute",left:0,right:0,top:0,bottom:0}} style={{background:"rgba(0,0,0,0.58)"}}><View/></Tap>
    <GlassSurface variant="sheet" radius={24} layout={{width:Math.min(width-32,336),padding:12,overflow:"hidden"}}>
      <Thumb item={item} contain height={height} cornerRadius={12} badges={false}/>
      <Label role="body" weight={600} oneLine marginTop={10} color={palette.text}>{item.name}</Label>
      <View layout={{flexDirection:"row",alignItems:"center"}}>
        {[1,2,3,4,5].map(n=><Tap key={n} label={t("batch.stars",{count:n})} onTap={()=>{store.setRating(item.id,item.star===n?0:n);close();}} layout={{flex:1,height:48,justifyContent:"center",alignItems:"center"}}>
          <SvgIcon name={item.star>=n?"star-filled":"star"} size={22} color={item.star>=n?palette.star:palette.text2}/>
        </Tap>)}
      </View>
      <ScrollView contentInsetAdjustmentBehavior="never" layout={{height:maxActionsH}}>
        <ScrollViewContent>
          {actions.map(([icon,label,run])=><Tap key={label} onTap={()=>{close();run();}} layout={{height:44,flexDirection:"row",alignItems:"center",paddingHorizontal:6}}>
            <View layout={{flex:1}}><Label role="body" color={palette.text}>{label}</Label></View><SvgIcon name={icon} color={palette.text} size={19}/>
          </Tap>)}
        </ScrollViewContent>
      </ScrollView>
    </GlassSurface>
  </View>
}
