import { useEffect, useMemo, useRef, useState } from "react";
import { Platform } from "nitro-ui-core";
import { View, GestureRecognizerState, PanGestureRecognizer, useSafeAreaInsets } from "nitro-ui-renderer";
import { useRoute } from "nitro-ui-navigation";
import { tr, useT } from "../../i18n/index.ts";
import {
  Label,
  Tap,
  Thumb,
  Toggle,
  viewerStage,
  darkroomPalette as p,
  useViewportWidth,
  useViewportHeight,
} from "../kit.tsx";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { safeBottomPadding } from "../chrome/panelScrollEdge.ts";
import { SvgIcon, type IconName } from "../icons.tsx";
import { choose, setStatusBarLight } from "../nativeBridge.ts";
import type { PhoenixItem } from "../protocol.ts";
import type { RootRoutes } from "../routes.ts";
import { usePhoenix } from "../store.tsx";
import {
  cancelEdit,
  cropTo,
  resetDraft,
  sameImageEdit,
  type EditorDraft,
  editAvailability,
  identity,
  rotate,
  UNIT,
  displayCrop,
  sourceCrop,
  dragCrop,
  type Handle,
  type ItemEdit,
} from "../imageEdit.ts";
import { Menu, Row, useTools } from "./ToolSheet.tsx";

export function ImageTools({ item, close }: { item: PhoenixItem; close: () => void }) {
  const t = useT();
  const store = usePhoenix(),
    { nav } = useTools();
  const reason = editAvailability(
    item.kind,
    item.ext,
    store.demoMode || !!store.libraryStats.extendedImageEdits,
  );
  if (reason === null) return null;
  if (reason) return <Row title={t("imagetools.editing_unavailable")} icon="info" detail={reason} />;
  if (!item.width || !item.height || (!store.demoMode && !store.libraryStats.imageEditVersion)) return null;
  return (
    <Row
      icon="crop"
      title={t("imagetools.edit_image")}
      onTap={() => {
        close();
        nav.push("Editor", { itemId: item.id });
      }}
    />
  );
}

function Overlay({
  edit,
  width,
  height,
  set,
}: {
  edit: ItemEdit;
  width: number;
  height: number;
  set: (e: ItemEdit) => void;
}) {
  const latest = useRef({ edit, width, height, set });
  latest.current = { edit, width, height, set };
  const controls = useMemo(
    () =>
      (["move", "nw", "ne", "sw", "se"] as Handle[]).map((handle) => {
        const pan = new PanGestureRecognizer();
        let base = identity;
        pan.maximumNumberOfTouches = 1;
        pan.onPan = (g, v) => {
          const state = latest.current;
          if (g.state === GestureRecognizerState.Began) base = state.edit;
          if (g.state === GestureRecognizerState.Cancelled || g.state === GestureRecognizerState.Failed) {
            state.set(base);
            return;
          }
          const t = g.translation(v);
          const crop = dragCrop(
            displayCrop(base),
            handle,
            (t.x * UNIT) / state.width,
            (t.y * UNIT) / state.height,
          );
          state.set({ ...base, crop: sourceCrop(base, crop) });
        };
        return { handle, gestures: [pan] };
      }),
    [],
  );
  const c = displayCrop(edit),
    x = (c.x * width) / UNIT,
    y = (c.y * height) / UNIT,
    w = (c.w * width) / UNIT,
    h = (c.h * height) / UNIT;
  const shade = (left: number, top: number, width: number, height: number) => (
    <View
      layout={{ position: "absolute", left, top, width, height }}
      style={{ background: "rgba(0,0,0,0.62)" }}
    />
  );
  return (
    <View layout={{ position: "absolute", left: 0, top: 0, width, height }}>
      {shade(0, 0, width, y)}
      {shade(0, y + h, width, height - y - h)}
      {shade(0, y, x, h)}
      {shade(x + w, y, width - x - w, h)}
      <View
        gestureRecognizers={controls[0]!.gestures}
        layout={{ position: "absolute", left: x, top: y, width: w, height: h, borderWidth: 1 }}
        style={{ borderColor: "#ffffff" }}
      >
        {[1, 2].map((i) => (
          <View
            key={i}
            isUserInteractionEnabled={false}
            layout={{ position: "absolute", left: 0, right: 0, top: 0, bottom: 0 }}
          >
            <View
              layout={{ position: "absolute", left: (w * i) / 3, top: 0, bottom: 0, width: 1 }}
              style={{ background: "rgba(255,255,255,0.48)" }}
            />
            <View
              layout={{ position: "absolute", top: (h * i) / 3, left: 0, right: 0, height: 1 }}
              style={{ background: "rgba(255,255,255,0.48)" }}
            />
          </View>
        ))}
      </View>
      {controls.slice(1).map(({ handle, gestures }) => {
        const left = handle.endsWith("w"),
          top = handle.startsWith("n");
        return (
          <View
            key={handle}
            gestureRecognizers={gestures}
            layout={{
              position: "absolute",
              left: x + (left ? 0 : w) - 22,
              top: y + (top ? 0 : h) - 22,
              width: 44,
              height: 44,
            }}
          >
            <View
              layout={{ position: "absolute", left: left ? 20 : 5, top: top ? 20 : 5, width: 19, height: 19 }}
            >
              <View
                layout={{ position: "absolute", left: 0, top: top ? 0 : 15, width: 19, height: 4 }}
                style={{ background: "#ffffff" }}
              />
              <View
                layout={{ position: "absolute", left: left ? 0 : 15, top: 0, width: 4, height: 19 }}
                style={{ background: "#ffffff" }}
              />
            </View>
          </View>
        );
      })}
    </View>
  );
}
const formats: Record<string, string> = { jpg: "JPEG", png: "PNG", webp: "WebP" };
export function Editor() {
  const t = useT();
  const aspects = [t("imagetools.aspect_freeform"), t("filter.square"), "4∶5", "16∶9", "9∶16"];
  const { itemId } = useRoute().params as RootRoutes["Editor"];
  const { close, nav } = useTools(),
    store = usePhoenix(),
    insets = useSafeAreaInsets();
  const item = store.getItem(itemId);
  const [saved] = useState(item?.imageEdit ?? identity);
  const prompting = useRef(false);
  const leaving = useRef(false);
  const [{ edit, ratio, previous }, setDraft] = useState<EditorDraft>({ edit: saved, ratio: 0 }),
    [before, compare] = useState(false),
    [copy, exporting] = useState(false);
  const [message, say] = useState(""),
    [busy, wait] = useState(false);
  const stats = store.libraryStats;
  const [removeLocation, strip] = useState(!!stats.removeLocation);
  const standard = item?.ext === "webp" ? "webp" : /^hei[cf]$/.test(item?.ext ?? "") ? "jpg" : "png";
  // Only an advertised desktop takes a chosen format; an older one keeps its source-dependent default.
  const options = stats.imageCopyFormats?.length ? stats.imageCopyFormats : [standard];
  const own = item?.ext === "jpeg" ? "jpg" : item?.ext;
  const [format, select] = useState(
    stats.imageCopyFormats?.length && own && options.includes(own) ? own : options.includes(standard) ? standard : options[0]!,
  );
  const availableW = useViewportWidth() - insets.left - insets.right - 48;
  const bottomPad = safeBottomPadding(insets.bottom, 12, Platform.OS === "ios");
  const availableH = Math.max(70, useViewportHeight() - insets.top - bottomPad - (copy ? 282 : 230));
  useEffect(() => {
    void setStatusBarLight(true);
  }, []);
  async function cancel(leave: () => void) {
    if (prompting.current) return;
    const decision = cancelEdit(saved, edit, copy, busy);
    if (decision === "wait") return;
    if (decision === "back") { exporting(false); return; }
    if (decision === "confirm") {
      prompting.current = true;
      try {
        const discard = tr("common.discard");
        const answer = await choose(tr("imagetools.discard_title"), [discard], discard, item?.name, tr("imagetools.keep_editing"));
        if (answer !== discard || !nav.isFocused()) return;
      } finally { prompting.current = false; }
    }
    leaving.current = true;
    leave();
  }
  useEffect(() => nav.addListener("beforeRemove", event => {
    if (leaving.current || cancelEdit(saved, edit, copy, busy) === "close") return;
    event.preventDefault();
    void cancel(() => nav.dispatch(event.data.action));
  }));
  if (!item)
    return (
      <Tap label={t("common.close")} onTap={close} layout={{ flex: 1, justifyContent: "center" }}>
        <Label role="body" color={p.text}>
          {t("viewerui.item_unavailable") + " · " + t("common.close")}
        </Label>
      </Tap>
    );
  const source = item,
    rotated = !before && edit.turns % 2;
  const ar = rotated ? item.height / item.width : item.width / item.height;
  const width = Math.min(availableW, availableH * ar),
    height = width / ar;
  function change(next: ItemEdit, preset = ratio) {
    compare(false);
    say("");
    setDraft({ edit: next, ratio: preset });
  }
  async function save() {
    if (busy || prompting.current) return;
    if (!copy) {
      if (!store.updateItem(itemId, { imageEdit: edit })) return;
      leaving.current = true;
      close();
      return;
    }
    wait(true);
    try {
      const duplicate = await store.saveCopy(source.id, edit, {
        format: stats.imageCopyFormats?.length ? format : undefined,
        removeLocation: stats.removeLocation ? removeLocation : undefined,
      });
      exporting(false);
      say(tr(duplicate ? "imagetools.already_in_library" : "imagetools.copy_saved"));
    } catch (e) {
      say(e instanceof Error ? e.message : tr("imagetools.could_not_save_copy"));
    } finally {
      wait(false);
    }
  }
  const tool = (icon: IconName, label: string, active = false) => (
    <View layout={{ minHeight: 60, alignItems: "center", justifyContent: "center", gap: 6 }}>
      <SvgIcon name={icon} size={25} color={active ? p.accent : p.text} />
      <Label role="micro" weight={500} oneLine color={active ? p.accent : p.text}>
        {label}
      </Label>
    </View>
  );
  return (
    <View
      layout={{
        flex: 1,
        paddingTop: insets.top,
        paddingBottom: bottomPad,
        paddingLeft: insets.left,
        paddingRight: insets.right,
      }}
      style={{ background: viewerStage(item) }}
    >
      <View layout={{ flexDirection: "row", alignItems: "center", paddingHorizontal: 18, height: 54 }}>
        <Tap
          onTap={() => void cancel(close)}
          layout={{ minWidth: 80, height: 44, justifyContent: "center" }}
        >
          <Label role="body" color={p.text}>
            {t(copy ? "imagetools.back" : "common.cancel")}
          </Label>
        </Tap>
        <View layout={{ flex: 1 }}>
          <Label role="title" oneLine align="center" color={p.text}>
            {t(copy ? "smart.save_a_copy" : before ? "imagetools.original" : "imagetools.edit_image")}
          </Label>
        </View>
        <Tap
          label={t("imagetools.save_image")}
          onTap={() => void save()}
          layout={{ minWidth: 80, height: 44, alignItems: "flex-end", justifyContent: "center" }}
        >
          <Label role="body" weight={600} color={p.accent}>
            {t(busy ? "imagetools.saving" : copy ? "common.save" : "common.done")}
          </Label>
        </Tap>
      </View>
      <View layout={{ flex: 1, justifyContent: "center", alignItems: "center" }}>
        <View layout={{ width, height }}>
          <Thumb
            item={{ ...item, imageEdit: before ? undefined : copy ? edit : { ...edit, crop: null } }}
            height={height}
            contain
            useOriginal
            badges={false}
          />
          {!before && !copy ? (
            <Overlay
              edit={edit}
              width={width}
              height={height}
              set={(next) => change(next, 0)}
            />
          ) : null}
        </View>
      </View>
      <View layout={{ alignSelf: "center", width: Math.min(520, availableW + 20), gap: 8 }}>
        <Label role="meta" align="center" lines={2} color={message ? p.accent : p.text2}>
          {message || item.name + " · " + item.ext.toUpperCase()}
        </Label>
        {copy ? (
          <GlassSurface dark variant="media" radius={20} layout={{ padding: 14, gap: 12, overflow: "hidden" }}>
            <Menu
              title={t("imagetools.copy_format")}
              choices={options.map((f) => formats[f]!)}
              selected={formats[format]}
              onPick={(label) => select(options.find((f) => formats[f] === label)!)}
              layout={{ flexDirection: "row", alignItems: "center", minHeight: 44, gap: 8 }}
            >
              <View layout={{ flex: 1 }}>
                <Label role="body" color={p.text}>
                  {t("filter.format")}
                </Label>
              </View>
              <Label role="body" color={p.accent}>
                {formats[format]!}
              </Label>
              {options.length > 1 ? <SvgIcon name="chevron-down" size={16} color={p.accent} /> : null}
            </Menu>
            {stats.removeLocation ? (
              <View layout={{ flexDirection: "row", alignItems: "center" }}>
                <View layout={{ flex: 1 }}>
                  <Label role="body" color={p.text}>
                    {t("imagetools.remove_location")}
                  </Label>
                </View>
                <Toggle label={t("imagetools.remove_location")} value={removeLocation} onChange={strip} />
              </View>
            ) : (
              <Label role="meta" color={p.text2}>
                {t("imagetools.location_may_remain")}
              </Label>
            )}
          </GlassSurface>
        ) : (
          <>
            <GlassSurface
              dark
              variant="media"
              radius={26}
              interactive
              layout={{ flexDirection: "row", paddingVertical: 6 }}
            >
              <Menu
                title={t("imagetools.crop_aspect")}
                choices={aspects}
                selected={aspects[ratio]}
                onPick={(label) => {
                  const i = aspects.indexOf(label);
                  change(
                    i
                      ? cropTo(edit, item.width, item.height, [1, 1, 4 / 5, 16 / 9, 9 / 16][i]!)
                      : { ...edit, crop: null },
                    i,
                  );
                }}
                layout={{ flex: 1 }}
              >
                {tool("crop", ratio ? aspects[ratio]! : t("viewer.crop"), !!edit.crop)}
              </Menu>
              <Tap
                label={t("viewer.rotate")}
                layout={{ flex: 1 }}
                onTap={() => change(rotate(edit), 0)}
              >
                {tool("rotate", t("viewer.rotate"))}
              </Tap>
              <Tap label={t("viewer.flip")} layout={{ flex: 1 }} onTap={() => change({ ...edit, flip_h: !edit.flip_h })}>
                {tool("flip", t("viewer.flip"))}
              </Tap>
              <Tap label={t("viewer.compare")} layout={{ flex: 1 }} onTap={() => compare(!before)}>
                {tool("compare", t(before ? "imagetools.after" : "imagetools.before"), before)}
              </Tap>
            </GlassSurface>
            <View
              layout={{
                flexDirection: "row",
                alignItems: "center",
                justifyContent: store.demoMode ? "center" : "space-between",
                paddingHorizontal: 10,
              }}
            >
              <Tap
                disabled={!previous && sameImageEdit(edit, identity)}
                onTap={() => {
                  compare(false);
                  say("");
                  setDraft(resetDraft);
                }}
                layout={{ height: 44, justifyContent: "center" }}
              >
                <Label role="body" color={p.text}>
                  {t(previous ? "imagetools.undo_reset" : "common.reset")}
                </Label>
              </Tap>
              {!store.demoMode ? (
                <Tap
                  onTap={() => {
                    if (store.connectionStatus === "connected") {
                      compare(false);
                      exporting(true);
                      say("");
                    } else say(tr("imagetools.reconnect_to_save_copy"));
                  }}
                  layout={{ height: 44, justifyContent: "center" }}
                >
                  <Label role="body" color={p.accent}>
                    {t("imagetools.save_as_new_item")}
                  </Label>
                </Tap>
              ) : null}
            </View>
          </>
        )}
      </View>
    </View>
  );
}
