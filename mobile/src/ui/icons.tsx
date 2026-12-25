// Bundled vector SVG icons rendered via NitroUI's native vector Image + tintColor.
// UI-only module (never imported by `node --test` unit tests).

import { useLayoutEffect, useRef } from "react";
import { setSymbol, supportsSymbols } from "./nativeBridge.ts";
import { Image, View, type ViewRef } from "nitro-ui-renderer";
import type { ImageLoader } from "nitro-ui-renderer/hybrids";
import type { RGBA } from "../theme.ts";
import { toCss } from "../theme.ts";
import settingsIcon from "../assets/icons/settings.svg";
import jumpIcon from "../assets/icons/jump.svg";
import untaggedIcon from "../assets/icons/untagged.svg";
import inboxIcon from "../assets/icons/inbox.svg";
import shuffleIcon from "../assets/icons/shuffle.svg";
import selectIcon from "../assets/icons/select.svg";
import markIcon from "../assets/icons/mark.svg";
import pauseIcon from "../assets/icons/pause.svg";
import skipBackIcon from "../assets/icons/skip-back.svg";
import skipForwardIcon from "../assets/icons/skip-forward.svg";
import fullscreenIcon from "../assets/icons/fullscreen.svg";
import fullscreenExitIcon from "../assets/icons/fullscreen-exit.svg";
import pipIcon from "../assets/icons/pip.svg";
import mutedIcon from "../assets/icons/muted.svg";
import volumeIcon from "../assets/icons/volume.svg";
import loopIcon from "../assets/icons/loop.svg";
import clockIcon from "../assets/icons/clock.svg";
import calendarIcon from "../assets/icons/calendar.svg";
import cropIcon from "../assets/icons/crop.svg";
import rotateIcon from "../assets/icons/rotate.svg";
import flipIcon from "../assets/icons/flip.svg";
import compareIcon from "../assets/icons/compare.svg";
import similarIcon from "../assets/icons/similar.svg";
import copyIcon from "../assets/icons/copy.svg";
import sizeIcon from "../assets/icons/size.svg";
import aspectIcon from "../assets/icons/aspect.svg";
import noteIcon from "../assets/icons/note.svg";
import linkIcon from "../assets/icons/link.svg";
import shapeIcon from "../assets/icons/shape.svg";
import eyeIcon from "../assets/icons/eye.svg";
import rangeIcon from "../assets/icons/range.svg";
import photosIcon from "../assets/icons/photos.svg";
import syncIcon from "../assets/icons/sync.svg";
import restoreIcon from "../assets/icons/restore.svg";
import chevronLeftIcon from "../assets/icons/chevron-left.svg";
import chevronRightIcon from "../assets/icons/chevron-right.svg";
import shareIcon from "../assets/icons/share.svg";
import ellipsisIcon from "../assets/icons/ellipsis.svg";
import infoIcon from "../assets/icons/info.svg";
import starIcon from "../assets/icons/star.svg";
import sortIcon from "../assets/icons/sort.svg";
import xmarkIcon from "../assets/icons/xmark.svg";
import libraryIcon from "../assets/icons/library.svg";
import serverIcon from "../assets/icons/server.svg";
import assistantIcon from "../assets/icons/assistant.svg";
import foldersIcon from "../assets/icons/folders.svg";
import gridIcon from "../assets/icons/grid.svg";
import heartIcon from "../assets/icons/heart.svg";
import heartOutlineIcon from "../assets/icons/heart-outline.svg";
import plusIcon from "../assets/icons/plus.svg";
import searchIcon from "../assets/icons/search.svg";
import sidebarIcon from "../assets/icons/sidebar.svg";
import slidersIcon from "../assets/icons/sliders.svg";
import starFilledIcon from "../assets/icons/star-filled.svg";
import tagIcon from "../assets/icons/tag.svg";
import trashIcon from "../assets/icons/trash.svg";
import videoIcon from "../assets/icons/video.svg";
import playIcon from "../assets/icons/play.svg";
import checkIcon from "../assets/icons/check.svg";
import composeIcon from "../assets/icons/compose.svg";
import arrowUpIcon from "../assets/icons/arrow-up.svg";
import bookmarkIcon from "../assets/icons/bookmark.svg";
import offlineIcon from "../assets/icons/offline.svg";
import importIcon from "../assets/icons/import.svg";
import pinIcon from "../assets/icons/pin.svg";
import chevronUpIcon from "../assets/icons/chevron-up.svg";
import chevronDownIcon from "../assets/icons/chevron-down.svg";
import minusIcon from "../assets/icons/minus.svg";
import qrcodeIcon from "../assets/icons/qrcode.svg";
import lockIcon from "../assets/icons/lock.svg";
import cameraIcon from "../assets/icons/camera.svg";
import sunIcon from "../assets/icons/sun.svg";

export type IconName =
  | "settings"
  | "jump"
  | "untagged"
  | "inbox"
  | "shuffle"
  | "select"
  | "mark"
  | "pause"
  | "skip-back"
  | "skip-forward"
  | "fullscreen"
  | "fullscreen-exit"
  | "pip"
  | "muted"
  | "volume"
  | "loop"
  | "clock"
  | "calendar"
  | "crop"
  | "rotate"
  | "flip"
  | "compare"
  | "similar"
  | "copy"
  | "size"
  | "aspect"
  | "note"
  | "link"
  | "shape"
  | "eye"
  | "range"

  | "search"
  | "sidebar"
  | "assistant"
  | "grid"
  | "photos"
  | "video"
  | "play"
  | "heart"
  | "heart-outline"
  | "tag"
  | "trash"
  | "folder"
  | "sliders"
  | "plus"
  | "chevron-left"
  | "chevron-right"
  | "chevron-down"
  | "chevron-up"
  | "share"
  | "ellipsis"
  | "info"
  | "star"
  | "star-filled"
  | "sort"
  | "xmark"
  | "library"
  | "server"
  | "check"
  | "compose"
  | "sync"
  | "restore"
  | "arrow-up"
  | "bookmark"
  | "offline"
  | "import"
  | "pin"
  | "minus"
  | "qrcode"
  | "lock"
  | "camera"
  | "sun";

const ICONS: Readonly<Record<IconName, ImageLoader>> = {
  settings: settingsIcon,
  jump: jumpIcon,
  untagged: untaggedIcon,
  inbox: inboxIcon,
  shuffle: shuffleIcon,
  select: selectIcon,
  mark: markIcon,
  pause: pauseIcon,
  "skip-back": skipBackIcon,
  "skip-forward": skipForwardIcon,
  fullscreen: fullscreenIcon,
  "fullscreen-exit": fullscreenExitIcon,
  pip: pipIcon,
  muted: mutedIcon,
  volume: volumeIcon,
  loop: loopIcon,
  clock: clockIcon,
  calendar: calendarIcon,
  crop: cropIcon,
  rotate: rotateIcon,
  flip: flipIcon,
  compare: compareIcon,
  similar: similarIcon,
  copy: copyIcon,
  size: sizeIcon,
  aspect: aspectIcon,
  note: noteIcon,
  link: linkIcon,
  shape: shapeIcon,
  eye: eyeIcon,
  range: rangeIcon,
  search: searchIcon,
  sidebar: sidebarIcon,
  assistant: assistantIcon,
  grid: gridIcon,
  photos: photosIcon,
  video: videoIcon,
  play: playIcon,
  heart: heartIcon,
  "heart-outline": heartOutlineIcon,
  tag: tagIcon,
  trash: trashIcon,
  folder: foldersIcon,
  sliders: slidersIcon,
  plus: plusIcon,
  "chevron-left": chevronLeftIcon,
  "chevron-right": chevronRightIcon,
  "chevron-down": chevronDownIcon,
  "chevron-up": chevronUpIcon,
  share: shareIcon,
  ellipsis: ellipsisIcon,
  info: infoIcon,
  star: starIcon,
  "star-filled": starFilledIcon,
  sort: sortIcon,
  xmark: xmarkIcon,
  library: libraryIcon,
  server: serverIcon,
  check: checkIcon,
  compose: composeIcon,
  sync: syncIcon,
  restore: restoreIcon,
  "arrow-up": arrowUpIcon,
  bookmark: bookmarkIcon,
  offline: offlineIcon,
  import: importIcon,
  pin: pinIcon,
  minus: minusIcon,
  qrcode: qrcodeIcon,
  lock: lockIcon,
  camera: cameraIcon,
  sun: sunIcon,
};

export interface SvgIconProps {
  readonly name: IconName;
  readonly color: RGBA;
  readonly size?: number;
}

const symbols: Record<IconName, string> = {
  settings: "gearshape",
  jump: "arrow.turn.down.right",
  untagged: "tag.slash",
  inbox: "tray",
  shuffle: "shuffle",
  select: "checkmark.circle",
  mark: "",
  pause: "pause.fill",
  "skip-back": "gobackward.10",
  "skip-forward": "goforward.10",
  fullscreen: "arrow.up.left.and.arrow.down.right",
  "fullscreen-exit": "arrow.down.right.and.arrow.up.left",
  pip: "pip",
  muted: "speaker.slash",
  volume: "speaker.wave.2",
  loop: "repeat",
  clock: "clock",
  calendar: "calendar",
  crop: "crop",
  rotate: "rotate.right",
  flip: "arrow.left.and.right.righttriangle.left.righttriangle.right",
  compare: "circle.lefthalf.filled",
  similar: "sparkle.magnifyingglass",
  copy: "doc.on.doc",
  size: "externaldrive",
  aspect: "aspectratio",
  note: "note.text",
  link: "link",
  shape: "rectangle.on.rectangle",
  eye: "eye",
  range: "ruler",
  search: "magnifyingglass", sidebar: "sidebar.left", assistant: "sparkles", grid: "square.grid.2x2",
  photos: "photo.on.rectangle", video: "play.rectangle", play: "play.fill", heart: "heart.fill", "heart-outline": "heart",
  tag: "tag", trash: "trash", folder: "folder", sliders: "slider.horizontal.3", plus: "plus",
  "chevron-left": "chevron.left", "chevron-right": "chevron.right", "chevron-down": "chevron.down", "chevron-up": "chevron.up",
  share: "square.and.arrow.up", ellipsis: "ellipsis", info: "info.circle", star: "star", "star-filled": "star.fill",
  sort: "arrow.up.arrow.down", xmark: "xmark", library: "list.bullet", server: "desktopcomputer",
  sync:"arrow.triangle.2.circlepath", restore:"arrow.uturn.backward", check: "checkmark", compose: "square.and.pencil", "arrow-up": "arrow.up", bookmark: "bookmark",
  offline: "arrow.down.circle", import: "square.and.arrow.down", pin: "pin", minus: "minus", qrcode: "qrcode.viewfinder", lock: "lock.fill",
  camera: "camera", sun: "sun.max",
};

function SymbolIcon({name, color, size = 18}: SvgIconProps) {
  const ref = useRef<ViewRef>(null);
  useLayoutEffect(() => {
    if (ref.current) setSymbol(ref.current, symbols[name], Math.round(size * 0.84), color);
  }, [name, size, color.r, color.g, color.b, color.a]);
  return <View ref={ref} isUserInteractionEnabled={false} layout={{width:size, height:size, flexShrink:0}}/>;
}

/** System symbols match the local type weight. Other platforms retain the vector set. */
export function SvgIcon({ name, color, size = 18 }: SvgIconProps) {
  if (symbols[name] && supportsSymbols()) return <SymbolIcon name={name} color={color} size={size}/>;
  return (
    <Image
      image={ICONS[name]}
      resizeMode="contain"
      layout={{ width: size, height: size, flexShrink: 0 }}
      style={{ tintColor: toCss(color) }}
    />
  );
}
