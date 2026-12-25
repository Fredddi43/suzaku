// Display names of filter values, shared by the search summary, Refine and Smart Folder rules.

import { tr, type TranslationKey } from "../i18n/core.ts";
import type { ColorFamily } from "./logic.ts";
import type { MediaKind } from "./protocol.ts";
import type { ShapeFilter } from "./studioContracts.ts";

const KIND_KEYS: Readonly<Record<MediaKind, TranslationKey>> = {
  image: "filter.photos",
  video: "nav.videos",
  animated_image: "filter.gifs",
  other: "filter.other",
};

const SHAPE_KEYS: Readonly<Record<ShapeFilter, TranslationKey>> = {
  portrait: "filter.portrait",
  square: "filter.square",
  landscape: "filter.landscape",
  panoramic: "filter.panoramic",
};

const COLOR_KEYS: Readonly<Record<ColorFamily, TranslationKey>> = {
  red: "smartui.color_red",
  orange: "smartui.color_orange",
  yellow: "smartui.color_yellow",
  green: "smartui.color_green",
  cyan: "smartui.color_cyan",
  blue: "smartui.color_blue",
  purple: "smartui.color_purple",
  pink: "smartui.color_pink",
  neutral: "smartui.color_neutral",
};

export const mediaKindLabel = (kind: MediaKind): string => tr(KIND_KEYS[kind]);
export const shapeFilterLabel = (shape: ShapeFilter): string => tr(SHAPE_KEYS[shape]);
export const colorRuleLabel = (color: ColorFamily): string => tr(COLOR_KEYS[color]);
