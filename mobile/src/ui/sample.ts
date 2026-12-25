// The sample is a navigable archive. Sets reuse bundled prints and clips to keep installation small.
import { DEMO_ART, posterPalette } from "./demoArt.ts";
import type { PhoenixFolder, PhoenixItem } from "./protocol.ts";

const stills = {
  oceanRocks: ["Tide pools",540,540,15696], cedarForest: ["Cedar grove",480,640,29517],
  coastDusk: ["Sunset",480,640,29328], alpineMist: ["Alpine mist",640,480,22154],
  desertDune: ["Dune",640,480,25579], prismGlass: ["Prism",480,640,18287],
  archLight: ["Light well",480,640,32815], ceramicStudio: ["Porcelain",540,540,10406],
  copperWave: ["Copper light",640,480,20105], editorialDoc: ["Editorial proof",480,640,17755],
  neonRain: ["Night lights",480,640,46926], uiStudy: ["Layout study",540,540,11778],
} as const;
const films = ["Ripples","Afterglow","Current","Spiral","Refraction","Transit"];
const clipSizes = [135663,150698,217178,145691,153374,241298];
const categories = ["Archives", "Costume studies", "Editorial", "Events", "Illustration", "Location scouting",
  "Motion", "Night sessions", "Personal projects", "Print", "Reference", "Studio", "Textures"];
const creators = ["Aki Matsuda","Aoi / 青井","Atelier North — 衣装制作とスタジオ撮影記録","Aya M.","Beni","Blue Room",
  "Chika","Chiyo ちよ","Dawn Works","Emi","Fumiko","Gaku","Hana Ito","Hikari","Hiro K.","Iori",
  "Jun","Kaede","Kaito","Kei","Lime Studio","Maki","Mio","Nagi","Natsuki","Nao","Oka","Pale Blue",
  "Rika","Sakura","Sora","Tomo","Umi","Violet","Wakana","Xing","Yuki","Yuzu","Zen","下北沢","明日香"];
const sessions = ["After the rain","Winter festival","Archive selects","Night market","Between seasons","Studio day",
  "Wardrobe and lighting tests — summer collection, alternate takes and final selects","Harbor walk","Autumn edition",
  "Morning rehearsal","Exhibition proofs","Last train","京都・夜の撮影会","Spring contact sheets"];
const sources = [...new Set(DEMO_ART.filter(key => !key.startsWith("study")))] as (keyof typeof stills)[];
const folders: PhoenixFolder[] = [], items: PhoenixItem[] = [];
const art = new Map<string,typeof DEMO_ART[number]>();
const movies = new Map<string,number>();
const base = Math.floor(Date.now() / 86400000) * 86400000;
function addFolder(id: string, name: string, parent: string | null, first: number, childCount: number) {
  const count = items.length - first;
  folders.push({ id,numericId:folders.length,name,color:["#de6b47","#6387be","#499485","#b4799f","#cf983e"][first%5],parent,parentId:parent,modifiedAt:items[first]?.createdAt ?? 0,
    childCount,itemCount:childCount ? 0 : count,recursiveItemCount:count,coverItemId:items[first]?.id });
}
categories.forEach((category,c) => {
  const root = "category-"+c, start = items.length;
  const people = c === 0 ? creators.length : c === 6 ? 1 : 3+(c*7)%9;
  for (let p=0;p<people;p++) {
    const name = creators[(p+3*c)%creators.length]!, creator = root+"-"+p, first = items.length;
    const sets = c===6 ? 1 : c===0 && !p ? 112 : 2+(p+c)%5;
    for (let j=0;j<sets;j++) {
      const set = creator+"-"+j, offset = items.length;
      const title = c===6 ? "Light loops" : sessions[(j+p+c)%sessions.length]!;
      const count = c===6 ? 6 : 8+(p*3+c+j)%9;
      for (let i=0;i<count;i++) {
        const id = "print-"+items.length;
        const film = c===6;
        const key = sources[(i+p*3+j+c)%sources.length]!;
        const [subject,width,height,size] = stills[key];
        const artwork = film ? DEMO_ART[24+i]! : key;
        art.set(id,artwork);
        if (film) movies.set(id,i);
        const createdAt = base - offset*7200000 - i*20000;
        items.push({id,name:(film ? films[i] : subject)+" · "+String(i+1).padStart(2,"0"),ext:film?"mp4":"jpg",
          width:film ? (i%3===0?360:540) : width,height:film ? (i%3===1?360:540) : height,
          size:film ? clipSizes[i]! : size,kind:film?"video":"image",durationMs:film?6000:undefined,
          folders:[set],createdAt,modifiedAt:createdAt,annotation:title+" · "+name,url:"",
          tags:i%8 ? [category,name,i%3===1?"Portfolio":"Reference",i%2?"Warm light":"Cool light"] : [],
          palettes:posterPalette(DEMO_ART.indexOf(artwork)),star:i%4 ? 0 : 3+(i+j)%3,
          favourite:(offset+i)%17===3,seen:(offset*7+i)%13<((p+j)%12)+1});
      }
      addFolder(set,String(j+1).padStart(3,"0")+"  "+title,creator,offset,0);
    }
    addFolder(creator,name,root,first,sets);
  }
  addFolder(root,category,null,start,people);
});
export const SAMPLE_TRASH = items.slice(0,8).map((item,i) => {
  const id = "discard-"+i;
  art.set(id,art.get(item.id)!);
  return { ...item,id,trashed:true,folders:[] };
});
export const SAMPLE_ART: ReadonlyMap<string,typeof DEMO_ART[number]> = art;
export const SAMPLE_MOVIES: ReadonlyMap<string,number> = movies;
export const SAMPLE_ITEMS: readonly PhoenixItem[] = items;
export const SAMPLE_FOLDERS: readonly PhoenixFolder[] = folders;
