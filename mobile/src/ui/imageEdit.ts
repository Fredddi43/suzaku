import { tr } from "../i18n/core.ts";

// Wire coordinates and order are phoenix_core::ItemEdit (crop, rotate, mirror).
export const UNIT = 65536;
export type Crop = { x: number; y: number; w: number; h: number };
export type ItemEdit = { turns: number; flip_h: boolean; crop: Crop | null };
export const identity: ItemEdit = { turns: 0, flip_h: false, crop: null };
export function sameImageEdit(a?: ItemEdit, b?: ItemEdit): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  if (a.turns !== b.turns || a.flip_h !== b.flip_h) return false;
  const ac = a.crop;
  const bc = b.crop;
  if (ac === bc) return true;
  if (!ac || !bc) return false;
  return ac.x === bc.x && ac.y === bc.y && ac.w === bc.w && ac.h === bc.h;
}
interface EditState { edit: ItemEdit; ratio: number }
export interface EditorDraft extends EditState { previous?: EditState }

/** A normal change starts a new draft, dropping the one-step Reset history. */
export function resetDraft(draft: EditorDraft): EditorDraft {
  const { edit, ratio, previous } = draft;
  return previous ?? { edit: identity, ratio: 0, previous: { edit, ratio } };
}

export function cancelEdit(saved: ItemEdit, current: ItemEdit, copy: boolean, busy: boolean) {
  if (busy) return "wait";
  if (copy) return "back";
  return sameImageEdit(saved, current) ? "close" : "confirm";
}

export function readEdit(raw: unknown): ItemEdit | undefined {
  const e = raw as ItemEdit;
  if (!e || ![0, 1, 2, 3].includes(e.turns) || typeof e.flip_h !== "boolean") return;
  const c = e.crop;
  if (
    c !== null &&
    (!c ||
      ![c.x, c.y, c.w, c.h].every(Number.isInteger) ||
      c.x < 0 ||
      c.y < 0 ||
      c.w < 1 ||
      c.h < 1 ||
      c.x + c.w > UNIT ||
      c.y + c.h > UNIT)
  )
    return;
  return e;
}
export function rotate(e: ItemEdit) {
  return { ...e, turns: (e.turns + (e.flip_h ? 3 : 1)) % 4 };
}
export function cropTo(e: ItemEdit, width: number, height: number, ratio: number): ItemEdit {
  const target = e.turns % 2 ? 1 / ratio : ratio;
  const w = Math.max(1, Math.round(UNIT * Math.min(1, (target * height) / width)));
  const h = Math.max(1, Math.round(UNIT * Math.min(1, width / (target * height))));
  return { ...e, crop: { w, h, x: Math.floor((UNIT - w) / 2), y: Math.floor((UNIT - h) / 2) } };
}
export function geometry(
  e: ItemEdit,
  width: number,
  height: number,
  frameW: number,
  frameH: number,
  contain: boolean,
) {
  const c = e.crop ?? { x: 0, y: 0, w: UNIT, h: UNIT };
  const w = (width * c.w) / UNIT,
    h = (height * c.h) / UNIT;
  const fit = contain ? Math.min : Math.max;
  const scale = fit(frameW / (e.turns % 2 ? h : w), frameH / (e.turns % 2 ? w : h));
  return {
    w: w * scale,
    h: h * scale,
    width: width * scale,
    height: height * scale,
    left: (-width * scale * c.x) / UNIT,
    top: (-height * scale * c.y) / UNIT,
  };
}

export function editAvailability(kind: string, ext: string, extended: boolean) {
  if (kind === "video") return tr("imagetools.unavailable_for_video");
  if (kind === "animated_image" || /^(gif|apng)$/.test(ext))
    return tr("imagetools.would_remove_animation");
  if (kind !== "image") return null;
  if (/^(heic|heif|avif|webp)$/.test(ext))
    return extended ? "" : tr("imagetools.update_desktop_for_format");
  return /^(jpe?g|png)$/.test(ext) ? "" : null;
}

// Display coordinates are post-rotation and post-mirror. Server crops always
// describe the untransformed source. Use integers to avoid round-trip drift.
const mirror=(c:Crop)=>({...c,x:UNIT-c.x-c.w});
const turn=(c:Crop):Crop=>({x:UNIT-c.y-c.h,y:c.x,w:c.h,h:c.w});
export function displayCrop(edit:ItemEdit):Crop {
  let c=edit.crop??{x:0,y:0,w:UNIT,h:UNIT};
  for(let n=0;n<edit.turns;n++)c=turn(c);
  return edit.flip_h?mirror(c):c;
}
export function sourceCrop(edit:ItemEdit,c:Crop):Crop {
  if(edit.flip_h)c=mirror(c);
  for(let n=edit.turns;n<4;n++)c=turn(c);
  return c;
}
export type Handle="move"|"nw"|"ne"|"sw"|"se";
export function dragCrop(c:Crop,handle:Handle,dx:number,dy:number):Crop {
  const clamp=(n:number,min:number,max:number)=>Math.min(max,Math.max(min,Math.round(n)));
  if(handle==="move")return {...c,x:clamp(c.x+dx,0,UNIT-c.w),y:clamp(c.y+dy,0,UNIT-c.h)};
  const minimum=Math.round(UNIT/12);
  const left=handle.endsWith("w"),top=handle.startsWith("n");
  const x=left?clamp(c.x+dx,0,c.x+c.w-minimum):c.x;
  const y=top?clamp(c.y+dy,0,c.y+c.h-minimum):c.y;
  return {x,y,w:left?c.x+c.w-x:clamp(c.w+dx,minimum,UNIT-x),h:top?c.y+c.h-y:clamp(c.h+dy,minimum,UNIT-y)};
}
