// In-content rows shared by the Wall, the folder view and Search: desktop-parity
// measured FilterStrip (Color · Tags · Shape · Rating · Types · Unseen · Favorites with
// clean overflow popover so pills never clip against the edge), removable ActiveFiltersBar,
// explicit scrollable pickers, and the collapsible/expandable Subfolder Strip.

import { useRef, useMemo, useEffect, useLayoutEffect, useState } from "react";
import { useT, type TranslateFn, type TranslationKey } from "../../i18n/index.ts";
import { usePhoenixCore } from "../store.tsx";
import { List, ScrollView, ScrollViewContent, View, ListDataSource, useKeyboardInset, useSafeAreaInsets, type ListItem, type ListRenderers, type ViewRef } from "nitro-ui-renderer";
import { formatCount, type MediaKind, type PhoenixFolder, type PhoenixItem } from "../protocol.ts";
import { COLOR_FAMILIES, type WindowFrame, FolderIcon, Label, Tap, Thumb, colorFamilyLabel, css, useTheme, useViewportWidth, withAlpha } from "../kit.tsx";
import { GlassPillGroup, GlassSurface } from "../chrome/ChromeGlass.tsx";
import { FrameOverlayPortal, useFrameInfo } from "../chrome/ChromeContext.tsx";
import { filterPickerBodyHeight, filterStripLayout, measureLabelWidth, type FilterFacetId, type FilterFacetMeasure } from "../chrome/geometry.ts";
import { useTextSize } from "../accessibility.ts";
import { SvgIcon, type IconName } from "../icons.tsx";
import { AnimatedPresence } from "../motion.tsx";
import { triggerHaptic } from "../nativeBridge.ts";
import type { ColorFamily } from "../logic.ts";
import { tagFilterActive, thumbnailRecord } from "../logic.ts";
import {
  GUTTER,
  SUBFOLDER_CARD_COVER_HEIGHT,
  SUBFOLDER_CARD_HEIGHT,
  SUBFOLDER_CARD_WIDTH,
  SUBFOLDER_GRID_GAP,
  SUBFOLDER_HEADER_HEIGHT,
  subfolderGridColumns,
  subfolderStripCardWidth,
} from "../gridLayout.ts";
import { storage } from "../storage.ts";
import type { RatingFilter, ShapeFilter } from "../studioContracts.ts";
import type { WallFilters } from "./wallFilters.tsx";
import type { HeaderRow } from "./Grid.tsx";

export const HEADER_HEIGHT = 68;
export const FILTER_STRIP_HEIGHT = 44;
export const ACTIVE_FILTERS_HEIGHT = 44;
export const SUBFOLDER_STRIP_HEIGHT = SUBFOLDER_CARD_HEIGHT;

export type ActiveFilterPicker = {
  kind: "color" | "shape" | "rating" | "type" | "more" | "active";
  anchor?: WindowFrame;
  overflow?: readonly FilterFacetId[];
} | null;

/** Converts `rgba(r, g, b, a)` into `rgba(r, g, b, 0)` so gradients fade without a grey light-mode band. */
function zeroAlphaOf(color: string): string {
  const m = /^rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)/.exec(color.trim());
  return m ? `rgba(${m[1]}, ${m[2]}, ${m[3]}, 0)` : "rgba(255, 255, 255, 0)";
}

/** Screen title with one meta line and an optional subtle gradient wash. */
export function ScreenHeader({ title, meta, ambientColor }: { readonly title: string; readonly meta?: string; readonly ambientColor?: string }) {
  const { palette } = useTheme();
  const clearStop = ambientColor === undefined ? undefined : zeroAlphaOf(ambientColor);
  const ambientGradient = ambientColor === undefined || clearStop === undefined
    ? undefined
    : {
        type: "linear-gradient" as const,
        colors: [clearStop, ambientColor, clearStop],
        start: { x: 0.5, y: 0 },
        end: { x: 0.5, y: 1 },
      };
  return (
    <View layout={{ minHeight: HEADER_HEIGHT, paddingHorizontal: GUTTER, paddingVertical: 8, justifyContent: "center", overflow: "hidden" }}>
      {ambientGradient === undefined ? null : (
        <View
          isUserInteractionEnabled={false}
          layout={{ position: "absolute", left: 0, right: 0, top: 0, height: HEADER_HEIGHT }}
          style={{ background: ambientGradient }}
        />
      )}
      <Label role="hero" oneLine align="start" color={palette.text}>
        {title}
      </Label>
      {meta === undefined ? null : (
        <Label role="meta" weight={400} oneLine align="start" color={palette.text3} marginTop={2}>
          {meta}
        </Label>
      )}
    </View>
  );
}

const KIND_LABEL_KEYS: Record<MediaKind, TranslationKey> = {
  image: "filter.photos",
  animated_image: "filter.gifs",
  video: "nav.videos",
  other: "filter.other",
};

const SHAPE_OPTIONS: readonly { readonly value: ShapeFilter | null; readonly labelKey: TranslationKey }[] = [
  { value: null, labelKey: "wall.any_shape" },
  { value: "portrait", labelKey: "filter.portrait" },
  { value: "landscape", labelKey: "filter.landscape" },
  { value: "square", labelKey: "filter.square" },
  { value: "panoramic", labelKey: "wall.panoramic_ratio" },
];

function shapeChipLabel(t: TranslateFn, shape: ShapeFilter | null): string {
  return t(shape === null ? "filter.shape" : `filter.${shape}`);
}

function ratingChipLabel(t: TranslateFn, rating: RatingFilter): string {
  if (rating.mode === "any") return t("filter.rating");
  if (rating.mode === "exact") return `=${rating.stars} ★`;
  return `≥${rating.stars} ★`;
}

function kindLabel(t: TranslateFn, kind: MediaKind): string {
  const key = KIND_LABEL_KEYS[kind];
  return key === undefined ? kind : t(key);
}

function typesChipLabel(t: TranslateFn, kinds: readonly MediaKind[], formats: readonly string[]): string {
  const count = kinds.length + formats.length;
  if (count === 0) return t("wall.types");
  if (kinds.length === 1 && formats.length === 0) return kindLabel(t, kinds[0]!);
  if (kinds.length === 0 && formats.length === 1) return formats[0]!.toUpperCase();
  return t("wall.types_count", { count });
}

function StripPill({
  label,
  accessibilityLabel,
  active,
  icon,
  dotColor,
  chevron = false,
  padX = 11,
  gapAfter = 8,
  onTap,
}: {
  readonly label: string;
  readonly accessibilityLabel?: string;
  readonly active: boolean;
  readonly icon?: IconName;
  readonly dotColor?: string;
  readonly chevron?: boolean;
  readonly padX?: number;
  readonly gapAfter?: number;
  readonly onTap: (frame?: WindowFrame) => void;
}) {
  const { palette } = useTheme();
  const ref = useRef<ViewRef>(null);
  const iconOnly = label === "";
  const pillContent = (
    <>
      {dotColor !== undefined ? (
        <View
          layout={{ width: 9, height: 9, marginRight: iconOnly ? 0 : 6 }}
          style={{ cornerRadius: 4.5, background: dotColor }}
        />
      ) : null}
      {icon !== undefined ? (
        <View layout={{ marginRight: iconOnly ? 0 : 5 }}>
          <SvgIcon name={icon} color={active ? palette.accent : palette.text2} size={14} />
        </View>
      ) : null}
      {iconOnly ? null : (
        <Label role="meta" weight={active ? 600 : 500} oneLine color={active ? palette.accent : palette.text}>
          {label}
        </Label>
      )}
      {chevron ? (
        <View layout={{ marginLeft: 4 }}>
          <SvgIcon name="chevron-down" color={active ? palette.accent : palette.text3} size={11} />
        </View>
      ) : null}
    </>
  );
  return (
    <View ref={ref} layout={{ height: 44, marginRight: gapAfter, justifyContent: "center", flexShrink: 0 }}>
      <Tap
        pulse
        haptic="selection"
        label={accessibilityLabel ?? label}
        selected={active}
        onTap={() => {
          let frame: WindowFrame | undefined;
          try { frame = ref.current?.getFrameInWindow(); } catch { /* fallback positioning */ }
          onTap(frame);
        }}
        layout={{
          height: 44,
          minWidth: 44,
          justifyContent: "center",
          alignItems: "center",
        }}
      >
        <View
          layout={{
            height: 34,
            minWidth: iconOnly ? 38 : undefined,
            paddingHorizontal: iconOnly ? 10 : padX,
            flexDirection: "row",
            alignItems: "center",
            justifyContent: "center",
            borderWidth: active ? 1 : 0,
          }}
          style={{
            cornerRadius: 17,
            background: active ? css(palette.accentSoft) : css(palette.ctl),
            borderColor: active ? css(withAlpha(palette.accent, 0.35)) : "transparent",
          }}
        >
          {pillContent}
        </View>
      </Tap>
    </View>
  );
}

export interface FilterStripProps {
  readonly filters: WallFilters;
  readonly colorFamily: ColorFamily | null;
  readonly onColor: (family: ColorFamily | null) => void;
  readonly onOpenTags: () => void;
  /** Opens explicit picker popover for Color / Shape / Rating / Types / More (no blind cycling). */
  readonly onOpenPicker?: (picker: Exclude<ActiveFilterPicker, null>) => void;
  /** Folder view only: whether the grid includes subfolders. */
  readonly subfolders?: { readonly on: boolean; readonly toggle: () => void };
  /** Horizontal outer padding; defaults to the shared 16pt screen gutter. */
  readonly paddingHorizontal?: number;
  /** Optional explicit container width; defaults to the active AppFrame content pane width. */
  readonly paneWidth?: number;
}

/**
 * Measured desktop-parity FilterStrip:
 * Color · Tags · Shape · Rating · Types · Unseen · Favorites
 * Lays out whole 36pt capsule pills within the shared 16pt gutters and collapses any remaining
 * facets into a trailing `More` popover so no pill is ever half-sliced at the screen edge.
 */
export function FilterStrip({
  filters,
  colorFamily,
  onColor,
  onOpenTags,
  onOpenPicker,
  paddingHorizontal = GUTTER,
  paneWidth,
}: FilterStripProps) {
  const t = useT();
  const frame = useFrameInfo();
  const viewportWidth = useViewportWidth();
  const effectiveWidth = paneWidth ?? (frame.width > 0 ? frame.width : viewportWidth);
  const textScale = useTextSize(13, true) / 13;
  const tagCount = filters.tagFilter.include.length + filters.tagFilter.exclude.length;
  const activeSwatch = colorFamily === null ? undefined : COLOR_FAMILIES.find((entry) => entry.id === colorFamily)?.rgb;
  const typeActive = filters.kinds.length > 0 || filters.formats.length > 0;

  // Desktop facet order: Color -> Tags -> Shape -> Rating -> Types -> Unseen -> Favorites.
  const facetDefs: readonly {
    readonly id: FilterFacetId;
    readonly label: string;
    readonly active: boolean;
    readonly icon?: IconName;
    readonly dotColor?: string;
    readonly chevron?: boolean;
    readonly onTap: (frame?: WindowFrame) => void;
  }[] = [
    {
      id: "color",
      label: colorFamily === null ? t("filter.color") : colorFamilyLabel(colorFamily),
      dotColor: activeSwatch,
      chevron: onOpenPicker !== undefined,
      active: colorFamily !== null,
      onTap: (frame) => {
        if (onOpenPicker) onOpenPicker({ kind: "color", anchor: frame });
        else onColor(null);
      },
    },
    {
      id: "tags",
      label: tagCount > 0 ? t("wall.tags_count", { count: tagCount }) : t("filter.tags"),
      icon: "tag",
      active: tagFilterActive(filters.tagFilter),
      onTap: onOpenTags,
    },
    {
      id: "shape",
      label: shapeChipLabel(t, filters.shape),
      icon: "shape",
      chevron: onOpenPicker !== undefined,
      active: filters.shape !== null,
      onTap: (frame) => {
        if (onOpenPicker) onOpenPicker({ kind: "shape", anchor: frame });
        else filters.setShape(null);
      },
    },
    {
      id: "rating",
      label: ratingChipLabel(t, filters.rating),
      icon: "star",
      chevron: onOpenPicker !== undefined,
      active: filters.rating.mode !== "any",
      onTap: (anchorFrame) => {
        if (onOpenPicker) onOpenPicker({ kind: "rating", anchor: anchorFrame });
        else filters.setRating({ mode: "any" });
      },
    },
    {
      id: "type",
      label: typesChipLabel(t, filters.kinds, filters.formats),
      chevron: onOpenPicker !== undefined,
      active: typeActive,
      onTap: (anchorFrame) => {
        if (onOpenPicker) onOpenPicker({ kind: "type", anchor: anchorFrame });
        else {
          filters.setKinds([]);
          filters.setFormats([]);
        }
      },
    },
    {
      id: "unseen",
      label: t("filter.unseen"),
      icon: "eye",
      active: filters.unseenOnly,
      onTap: () => filters.setUnseenOnly(!filters.unseenOnly),
    },
    {
      id: "favorites",
      label: t("nav.favorites"),
      icon: filters.favoritesOnly ? "heart" : "heart-outline",
      active: filters.favoritesOnly,
      onTap: () => filters.setFavoritesOnly(!filters.favoritesOnly),
    },
  ];

  const measures: readonly FilterFacetMeasure[] = facetDefs.map((entry) => ({
    id: entry.id,
    label: entry.label,
    hasLeading: entry.icon !== undefined || entry.dotColor !== undefined,
    hasChevron: entry.chevron === true,
  }));

  // First pass without overflow active count to learn which facets overflow, then refine count if needed.
  const initialPlan = filterStripLayout(effectiveWidth, measures, textScale, 0, paddingHorizontal, t("library.more"));
  const initialOverflowSet = new Set(initialPlan.overflow);
  const initialOverflowActive = facetDefs.filter((f) => initialOverflowSet.has(f.id) && f.active).length;
  const plan =
    initialOverflowActive > 0
      ? filterStripLayout(effectiveWidth, measures, textScale, initialOverflowActive, paddingHorizontal, t("wall.more_count", { count: initialOverflowActive }))
      : initialPlan;

  const visibleSet = new Set(plan.visible);
  const visibleFacets = facetDefs.filter((f) => visibleSet.has(f.id));
  const overflowSet = new Set(plan.overflow);
  const overflowActiveCount = facetDefs.filter((f) => overflowSet.has(f.id) && f.active).length;

  return (
    <View layout={{ height: FILTER_STRIP_HEIGHT, paddingHorizontal, justifyContent: "center", overflow: "visible" }}>
      <GlassPillGroup spacing={plan.gap} layout={{ flexDirection: "row", alignItems: "center" }}>
        {visibleFacets.map((entry, idx) => (
          <StripPill
            key={entry.id}
            label={entry.label}
            icon={entry.icon}
            dotColor={entry.dotColor}
            chevron={entry.chevron}
            active={entry.active}
            padX={plan.padX}
            gapAfter={idx === visibleFacets.length - 1 && plan.overflow.length === 0 ? 0 : plan.gap}
            onTap={entry.onTap}
          />
        ))}
        {plan.overflow.length > 0 ? (
          <StripPill
            label={plan.compactMore ? (overflowActiveCount > 0 ? String(overflowActiveCount) : "") : overflowActiveCount > 0 ? t("wall.more_count", { count: overflowActiveCount }) : t("library.more")}
            accessibilityLabel={overflowActiveCount > 0 ? t("wall.more_filters_active", { count: overflowActiveCount }) : t("wall.more_filters")}
            icon="sliders"
            active={overflowActiveCount > 0}
            padX={plan.padX}
            gapAfter={0}
            onTap={(anchorFrame) => {
              if (onOpenPicker) onOpenPicker({ kind: "more", anchor: anchorFrame, overflow: plan.overflow });
              else onOpenTags();
            }}
          />
        ) : null}
      </GlassPillGroup>
    </View>
  );
}

/** True when any removable filter facet is active. */
export function hasActiveWallFilters(filters: WallFilters, colorFamily: ColorFamily | null): boolean {
  return filters.active > 0 || colorFamily !== null;
}

/**
 * Measured one-tap removable filter pills (`+ Travel ×`, `− Draft ×`, `≥4 ★ ×`, `Panoramic ×`,
 * `JPG ×`, `Unseen ×`, `Favorites ×`) with a matching `Clear all` pill pinned at the trailing
 * 16pt gridline. Collapses excess pills into `+N more` so no pill is ever sliced under `Clear all`.
 */
export function ActiveFiltersBar({
  filters,
  colorFamily,
  onColor,
  onOpenPicker,
  paddingHorizontal = GUTTER,
  paneWidth,
}: {
  readonly filters: WallFilters;
  readonly colorFamily: ColorFamily | null;
  readonly onColor: (family: ColorFamily | null) => void;
  readonly onOpenPicker?: (picker: Exclude<ActiveFilterPicker, null>) => void;
  readonly paddingHorizontal?: number;
  readonly paneWidth?: number;
}) {
  const t = useT();
  const { palette } = useTheme();
  const frame = useFrameInfo();
  const viewportWidth = useViewportWidth();
  const textScale = useTextSize(13, true) / 13;
  const moreRef = useRef<ViewRef>(null);
  if (!hasActiveWallFilters(filters, colorFamily)) return null;

  const removeInclude = (tag: string) => {
    void triggerHaptic("selection");
    filters.setTagFilter({
      ...filters.tagFilter,
      include: filters.tagFilter.include.filter((entry) => entry !== tag),
    });
  };
  const removeExclude = (tag: string) => {
    void triggerHaptic("selection");
    filters.setTagFilter({
      ...filters.tagFilter,
      exclude: filters.tagFilter.exclude.filter((entry) => entry !== tag),
    });
  };
  const removeFormat = (fmt: string) => {
    void triggerHaptic("selection");
    filters.setFormats(filters.formats.filter((entry) => entry !== fmt));
  };
  const removeKind = (kind: MediaKind) => {
    void triggerHaptic("selection");
    filters.setKinds(filters.kinds.filter((entry) => entry !== kind));
  };
  const clearAll = () => {
    void triggerHaptic("light");
    filters.clear();
    onColor(null);
  };

  const swatchRgb = colorFamily === null ? undefined : COLOR_FAMILIES.find((entry) => entry.id === colorFamily)?.rgb;

  type ActivePillSpec = {
    readonly key: string;
    readonly label: string;
    readonly onRemove: () => void;
    readonly danger?: boolean;
    readonly swatch?: string;
  };
  const allPills: ActivePillSpec[] = [
    ...(colorFamily !== null ? [{ key: "color", label: colorFamilyLabel(colorFamily), onRemove: () => { void triggerHaptic("selection"); onColor(null); }, swatch: swatchRgb }] : []),
    ...filters.tagFilter.include.map((tag) => ({ key: `inc:${tag}`, label: `+ ${tag}`, onRemove: () => removeInclude(tag) })),
    ...filters.tagFilter.exclude.map((tag) => ({ key: `exc:${tag}`, label: `− ${tag}`, onRemove: () => removeExclude(tag), danger: true })),
    ...(filters.shape !== null ? [{ key: "shape", label: shapeChipLabel(t, filters.shape), onRemove: () => { void triggerHaptic("selection"); filters.setShape(null); } }] : []),
    ...(filters.rating.mode !== "any" ? [{ key: "rating", label: ratingChipLabel(t, filters.rating), onRemove: () => { void triggerHaptic("selection"); filters.setRating({ mode: "any" }); } }] : []),
    ...filters.kinds.map((k) => ({ key: `kind:${k}`, label: kindLabel(t, k), onRemove: () => removeKind(k) })),
    ...filters.formats.map((fmt) => ({ key: `fmt:${fmt}`, label: fmt.toUpperCase(), onRemove: () => removeFormat(fmt) })),
    ...(filters.unseenOnly ? [{ key: "unseen", label: t("filter.unseen"), onRemove: () => { void triggerHaptic("selection"); filters.setUnseenOnly(false); } }] : []),
    ...(filters.favoritesOnly ? [{ key: "fav", label: t("nav.favorites"), onRemove: () => { void triggerHaptic("selection"); filters.setFavoritesOnly(false); } }] : []),
  ];

  const effectiveWidth = paneWidth ?? (frame.width > 0 ? frame.width : viewportWidth);
  const usable = Math.max(160, Math.floor(effectiveWidth) - paddingHorizontal * 2);
  const gap = 8;
  const clearW = Math.ceil(24 + measureLabelWidth(t("wall.clear_all"), textScale) + 6);
  const pillBudget = Math.max(80, usable - clearW - gap);
  const widthOf = (entry: ActivePillSpec) =>
    Math.ceil(24 + (entry.swatch ? 14 : 0) + measureLabelWidth(entry.label, textScale) + 18 + 6);

  const visiblePills: ActivePillSpec[] = [];
  let used = 0;
  for (let i = 0; i < allPills.length; i += 1) {
    const entry = allPills[i]!;
    const w = widthOf(entry);
    const remainingAfter = allPills.length - (i + 1);
    const summaryW = remainingAfter > 0 ? Math.ceil(24 + measureLabelWidth(`+${remainingAfter}`, textScale) + 6) + gap : 0;
    const nextUsed = used + (visiblePills.length > 0 ? gap : 0) + w;
    if (nextUsed + summaryW <= pillBudget) {
      visiblePills.push(entry);
      used = nextUsed;
    } else {
      break;
    }
  }
  const hiddenCount = allPills.length - visiblePills.length;

  const renderPill = (entry: ActivePillSpec, isLast: boolean) => {
    const danger = entry.danger === true;
    const tone = danger ? palette.heart : palette.accent;
    const content = (
      <>
        {entry.swatch !== undefined ? (
          <View
            layout={{ width: 8, height: 8, marginRight: 6 }}
            style={{ cornerRadius: 4, background: entry.swatch }}
          />
        ) : null}
        <Label role="meta" weight={600} oneLine color={palette.text}>
          {entry.label}
        </Label>
        <View layout={{ marginLeft: 6 }}>
          <SvgIcon name="xmark" color={tone} size={11} />
        </View>
      </>
    );
    return (
      <Tap
        key={entry.key}
        pulse
        label={t("wall.remove_filter", { name: entry.label })}
        onTap={entry.onRemove}
        layout={{
          height: 44,
          marginRight: isLast ? 0 : gap,
          justifyContent: "center",
          flexShrink: 0,
        }}
      >
        <View
          layout={{
            height: 32,
            paddingLeft: 11,
            paddingRight: 9,
            flexDirection: "row",
            alignItems: "center",
            borderWidth: 1,
          }}
          style={{
            cornerRadius: 16,
            background: danger ? css(withAlpha(palette.heart, 0.14)) : css(palette.accentSoft),
            borderColor: danger ? css(withAlpha(palette.heart, 0.35)) : css(withAlpha(palette.accent, 0.3)),
          }}
        >
          {content}
        </View>
      </Tap>
    );
  };

  return (
    <View layout={{ height: ACTIVE_FILTERS_HEIGHT, paddingHorizontal, flexDirection: "row", alignItems: "center" }}>
      <View layout={{ flex: 1, flexDirection: "row", alignItems: "center" }}>
        {visiblePills.map((entry, idx) => renderPill(entry, idx === visiblePills.length - 1 && hiddenCount === 0))}
        {hiddenCount > 0 ? (
          <View ref={moreRef} layout={{ height: 44, justifyContent: "center" }}>
            <Tap
              pulse
              haptic="selection"
              label={t("wall.more_active_filters", { count: hiddenCount })}
              onTap={() => {
                let anchor: WindowFrame | undefined;
                try { anchor = moreRef.current?.getFrameInWindow(); } catch { /* fallback positioning */ }
                if (onOpenPicker) onOpenPicker({ kind: "active", anchor });
                else clearAll();
              }}
              layout={{ height: 44, justifyContent: "center" }}
            >
              <View
                layout={{ height: 32, paddingHorizontal: 11, justifyContent: "center" }}
                style={{ cornerRadius: 16, background: css(palette.ctl) }}
              >
                <Label role="meta" weight={600} oneLine color={palette.accent}>
                  {`+${hiddenCount}`}
                </Label>
              </View>
            </Tap>
          </View>
        ) : null}
      </View>
      <Tap
        pulse
        label={t("wall.clear_all_filters")}
        onTap={clearAll}
        layout={{ height: 44, marginLeft: gap, paddingLeft: 6, justifyContent: "center", flexShrink: 0 }}
      >
        <Label role="meta" weight={600} oneLine color={palette.text2}>
          {t("wall.clear_all")}
        </Label>
      </Tap>
    </View>
  );
}

const RATING_MIN_CHOICES: readonly (1 | 2 | 3 | 4 | 5)[] = [1, 2, 3, 4, 5];
const RATING_EXACT_CHOICES: readonly (0 | 1 | 2 | 3 | 4 | 5)[] = [0, 1, 2, 3, 4, 5];
const ALL_KINDS: readonly MediaKind[] = ["image", "animated_image", "video", "other"];
const COMMON_EXTENSIONS = ["jpg", "png", "webp", "gif", "mp4", "mov", "webm", "heic", "raw", "pdf"] as const;

function OverlayOrigin({
  picker,
  layoutKey,
  onOrigin,
}: {
  readonly picker: ActiveFilterPicker;
  readonly layoutKey: string;
  readonly onOrigin: (frame: WindowFrame) => void;
}) {
  const ref = useRef<ViewRef>(null);
  useLayoutEffect(() => {
    if (picker === null) return;
    try {
      const frame = ref.current?.getFrameInWindow();
      if (frame !== undefined) onOrigin(frame);
    } catch { /* not measurable: the popover keeps its fallback position */ }
  }, [picker, layoutKey]);
  return <View ref={ref} isUserInteractionEnabled={false} layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0 }} />;
}

export interface FilterPickerPopoverProps {
  readonly picker: ActiveFilterPicker;
  readonly filters: WallFilters;
  readonly colorFamily: ColorFamily | null;
  readonly onColor: (family: ColorFamily | null) => void;
  readonly onClose: () => void;
  /** Optional handler to switch from the `"more"` overflow list into a facet's dedicated picker. */
  readonly onSelectPicker?: (next: Exclude<ActiveFilterPicker, null>) => void;
  /** Optional handler to open the Tags & Formats sheet from the `"more"` overflow list. */
  readonly onOpenTags?: () => void;
  readonly topOffset?: number;
}

/** Explicit scrollable picker popover for Color, Shape, Rating, Types/Formats and overflow More filters. */
export function FilterPickerPopover({
  picker,
  filters,
  colorFamily,
  onColor,
  onClose,
  onSelectPicker,
  onOpenTags,
  topOffset = 120,
}: FilterPickerPopoverProps) {
  const t = useT();
  const { palette } = useTheme();
  const frame = useFrameInfo();
  const insets = useSafeAreaInsets();
  const keyboard = useKeyboardInset();
  const lastPicker = useRef<ActiveFilterPicker>(null);
  if (picker !== null) lastPicker.current = picker;
  const shown = (picker ?? lastPicker.current)?.kind;
  const overflowFacets = (picker ?? lastPicker.current)?.overflow ?? ["rating", "type", "unseen", "favorites"];

  const [ratingTab, setRatingTab] = useState<"min" | "exact">(() =>
    filters.rating.mode === "exact" ? "exact" : "min",
  );
  const [draftKinds, setDraftKinds] = useState<readonly MediaKind[]>(filters.kinds);
  const [draftFormats, setDraftFormats] = useState<readonly string[]>(filters.formats);

  useEffect(() => {
    if (picker?.kind === "rating") {
      setRatingTab(filters.rating.mode === "exact" ? "exact" : "min");
    } else if (picker?.kind === "type") {
      setDraftKinds(filters.kinds);
      setDraftFormats(filters.formats);
    }
  }, [picker, filters.rating.mode, filters.kinds, filters.formats]);

  const [origin, setOrigin] = useState<WindowFrame | null>(null);
  const [portalMounted, setPortalMounted] = useState(picker !== null);
  useEffect(() => {
    if (picker !== null) {
      setPortalMounted(true);
      return;
    }
    const timer = setTimeout(() => setPortalMounted(false), 140);
    return () => clearTimeout(timer);
  }, [picker]);
  const layoutKey = `${frame.width}:${frame.height}:${frame.contentX}:${keyboard}`;
  const anchor = picker?.anchor;
  const topSafe = Math.max(8, frame.scrollTop + 4);
  const bottomSafe = Math.max(12, keyboard > 0 ? keyboard + insets.bottom + 8 : frame.scrollBottom + 8);
  const availableH = origin !== null && origin.height > 80
    ? Math.max(160, origin.height - topSafe - bottomSafe)
    : Math.max(160, frame.height - topSafe - bottomSafe);
  const estimatedHeight = Math.min(
    availableH,
    shown === "type" ? 360 : shown === "rating" ? 330 : shown === "more" ? Math.max(180, overflowFacets.length * 48 + 56) : shown === "color" ? 280 : 260,
  );
  let place: { left: number; top: number; width: number; maxHeight: number } | null = null;
  if (picker !== null && anchor !== undefined && origin !== null && origin.width > 32) {
    const paneLeft = Math.max(0, frame.contentX - origin.x);
    const paneWidth = frame.contentW > 32 ? frame.contentW : origin.width;
    const width = Math.min(340, Math.max(200, paneWidth - GUTTER * 2));
    const below = anchor.y - origin.y + anchor.height + 6;
    const above = anchor.y - origin.y - estimatedHeight - 6;
    const centre = anchor.x - origin.x + anchor.width / 2;
    const maxTop = Math.max(topSafe, origin.height - bottomSafe - estimatedHeight);
    const chosenTop =
      below + estimatedHeight <= origin.height - bottomSafe
        ? Math.max(topSafe, below)
        : above >= topSafe
          ? above
          : maxTop;
    place = {
      left: Math.max(paneLeft + GUTTER, Math.min(paneLeft + paneWidth - GUTTER - width, Math.round(centre - width / 2))),
      top: Math.round(chosenTop),
      width,
      maxHeight: Math.max(160, origin.height - bottomSafe - chosenTop),
    };
  }
  const lastPlace = useRef(place);
  if (place !== null) lastPlace.current = place;
  const at = picker === null ? lastPlace.current : place;
  const maxBodyHeight = Math.max(140, (at?.maxHeight ?? availableH) - 24);
  const textScale = useTextSize(13, true) / 13;
  const cardWidth = at?.width ?? Math.min(340, Math.max(240, frame.width - GUTTER * 2));
  const extOptions = useMemo(() => {
    const set = new Set<string>(COMMON_EXTENSIONS);
    for (const f of draftFormats) set.add(f.toLowerCase());
    return [...set];
  }, [draftFormats]);
  const activeEntries = useMemo(() => {
    const list: { readonly key: string; readonly label: string; readonly danger?: boolean; readonly swatch?: string; readonly onRemove: () => void }[] = [];
    if (colorFamily !== null) {
      const swatch = COLOR_FAMILIES.find((entry) => entry.id === colorFamily)?.rgb;
      list.push({ key: "color", label: t("wall.active_color", { value: colorFamilyLabel(colorFamily) }), swatch, onRemove: () => { void triggerHaptic("selection"); onColor(null); } });
    }
    for (const tag of filters.tagFilter.include) {
      list.push({
        key: `inc:${tag}`,
        label: `+ ${tag}`,
        onRemove: () => {
          void triggerHaptic("selection");
          filters.setTagFilter({ ...filters.tagFilter, include: filters.tagFilter.include.filter((t) => t !== tag) });
        },
      });
    }
    for (const tag of filters.tagFilter.exclude) {
      list.push({
        key: `exc:${tag}`,
        label: `− ${tag}`,
        danger: true,
        onRemove: () => {
          void triggerHaptic("selection");
          filters.setTagFilter({ ...filters.tagFilter, exclude: filters.tagFilter.exclude.filter((t) => t !== tag) });
        },
      });
    }
    if (filters.shape !== null) {
      list.push({ key: "shape", label: t("wall.active_shape", { value: shapeChipLabel(t, filters.shape) }), onRemove: () => { void triggerHaptic("selection"); filters.setShape(null); } });
    }
    if (filters.rating.mode !== "any") {
      list.push({ key: "rating", label: t("wall.active_rating", { value: ratingChipLabel(t, filters.rating) }), onRemove: () => { void triggerHaptic("selection"); filters.setRating({ mode: "any" }); } });
    }
    for (const k of filters.kinds) {
      list.push({ key: `kind:${k}`, label: kindLabel(t, k), onRemove: () => { void triggerHaptic("selection"); filters.setKinds(filters.kinds.filter((x) => x !== k)); } });
    }
    for (const fmt of filters.formats) {
      list.push({ key: `fmt:${fmt}`, label: fmt.toUpperCase(), onRemove: () => { void triggerHaptic("selection"); filters.setFormats(filters.formats.filter((x) => x !== fmt)); } });
    }
    if (filters.unseenOnly) {
      list.push({ key: "unseen", label: t("wall.unseen_only"), onRemove: () => { void triggerHaptic("selection"); filters.setUnseenOnly(false); } });
    }
    if (filters.favoritesOnly) {
      list.push({ key: "fav", label: t("wall.favorites_only"), onRemove: () => { void triggerHaptic("selection"); filters.setFavoritesOnly(false); } });
    }
    return list;
  }, [colorFamily, filters, onColor, t]);
  const naturalBodyHeight = useMemo(() => {
    if (!shown) return 220;
    return filterPickerBodyHeight({
      kind: shown,
      cardWidth,
      textScale,
      overflowCount: overflowFacets.length,
      activeCount: activeEntries.length,
      ratingChoiceCount: (ratingTab === "min" ? RATING_MIN_CHOICES : RATING_EXACT_CHOICES).length,
      kindCount: ALL_KINDS.length,
      extOptions,
      colorCount: COLOR_FAMILIES.length,
    });
  }, [shown, overflowFacets.length, activeEntries.length, ratingTab, extOptions, cardWidth, textScale]);
  const needsScroll = naturalBodyHeight > maxBodyHeight;

  const toggleDraftKind = (k: MediaKind) => {
    void triggerHaptic("selection");
    setDraftKinds((prev) => prev.includes(k) ? prev.filter((x) => x !== k) : [...prev, k]);
  };
  const toggleDraftFormat = (ext: string) => {
    void triggerHaptic("selection");
    setDraftFormats((prev) => prev.includes(ext) ? prev.filter((x) => x !== ext) : [...prev, ext]);
  };
  const applyTypes = () => {
    void triggerHaptic("selection");
    filters.setKinds(draftKinds);
    filters.setFormats(draftFormats);
    onClose();
  };

  const pickerBody = (
    <View>
            {shown === "active" ? (
              <View>
                <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingHorizontal: 8, paddingBottom: 6 }}>
                  <Label role="meta" weight={600} oneLine color={palette.text2}>
                    {t("wall.active_filters")}
                  </Label>
                  {activeEntries.length > 0 ? (
                    <Tap
                      label={t("wall.clear_all_filters")}
                      onTap={() => {
                        void triggerHaptic("light");
                        filters.clear();
                        onColor(null);
                        onClose();
                      }}
                      layout={{ height: 34, paddingHorizontal: 10, justifyContent: "center" }}
                      style={{ cornerRadius: 17, background: css(palette.ctl) }}
                    >
                      <Label role="meta" weight={600} oneLine color={palette.accent}>{t("wall.clear_all")}</Label>
                    </Tap>
                  ) : null}
                </View>
                {activeEntries.length === 0 ? (
                  <View layout={{ paddingHorizontal: 8, paddingVertical: 10 }}>
                    <Label role="meta" color={palette.text3}>{t("wall.no_active_filters")}</Label>
                  </View>
                ) : activeEntries.map((entry, idx) => (
                  <View key={entry.key}>
                    {idx > 0 ? <View layout={{ height: 1, marginHorizontal: 8 }} style={{ background: css(palette.hair) }} /> : null}
                    <Tap
                      label={t("wall.remove_filter", { name: entry.label })}
                      onTap={() => {
                        entry.onRemove();
                        if (activeEntries.length <= 1) onClose();
                      }}
                      layout={{ height: 44, paddingHorizontal: 8, flexDirection: "row", alignItems: "center" }}
                    >
                      {entry.swatch !== undefined ? (
                        <View layout={{ width: 10, height: 10, marginRight: 8 }} style={{ cornerRadius: 5, background: entry.swatch }} />
                      ) : null}
                      <View layout={{ flex: 1, marginRight: 8 }}>
                        <Label role="body" weight={500} oneLine color={entry.danger ? palette.heart : palette.text}>
                          {entry.label}
                        </Label>
                      </View>
                      <SvgIcon name="xmark" color={entry.danger ? palette.heart : palette.text2} size={13} />
                    </Tap>
                  </View>
                ))}
              </View>
            ) : null}

            {shown === "more" ? (
              <View>
                <View layout={{ paddingHorizontal: 8, paddingBottom: 6 }}>
                  <Label role="meta" weight={600} oneLine color={palette.text2}>
                    {t("wall.more_filters")}
                  </Label>
                </View>
                {overflowFacets.map((facet, idx) => {
                  const rowInfo = (() => {
                    switch (facet) {
                      case "color":
                        return {
                          icon: "sliders" as IconName,
                          label: t("filter.color"),
                          value: colorFamily ? colorFamilyLabel(colorFamily) : undefined,
                          active: colorFamily !== null,
                          toggle: false,
                          onPress: () => onSelectPicker?.({ kind: "color", anchor: picker?.anchor }),
                        };
                      case "tags": {
                        const n = filters.tagFilter.include.length + filters.tagFilter.exclude.length;
                        return {
                          icon: "tag" as IconName,
                          label: t("filter.tags"),
                          value: n > 0 ? String(n) : undefined,
                          active: n > 0,
                          toggle: false,
                          onPress: () => { onClose(); onOpenTags?.(); },
                        };
                      }
                      case "shape":
                        return {
                          icon: "shape" as IconName,
                          label: t("filter.shape"),
                          value: filters.shape ? shapeChipLabel(t, filters.shape) : undefined,
                          active: filters.shape !== null,
                          toggle: false,
                          onPress: () => onSelectPicker?.({ kind: "shape", anchor: picker?.anchor }),
                        };
                      case "rating":
                        return {
                          icon: "star" as IconName,
                          label: t("filter.rating"),
                          value: filters.rating.mode !== "any" ? ratingChipLabel(t, filters.rating) : undefined,
                          active: filters.rating.mode !== "any",
                          toggle: false,
                          onPress: () => onSelectPicker?.({ kind: "rating", anchor: picker?.anchor }),
                        };
                      case "type": {
                        const typeActive = filters.kinds.length > 0 || filters.formats.length > 0;
                        return {
                          icon: "grid" as IconName,
                          label: t("wall.types_and_formats"),
                          value: typeActive ? typesChipLabel(t, filters.kinds, filters.formats) : undefined,
                          active: typeActive,
                          toggle: false,
                          onPress: () => onSelectPicker?.({ kind: "type", anchor: picker?.anchor }),
                        };
                      }
                      case "unseen":
                        return {
                          icon: "eye" as IconName,
                          label: t("filter.unseen"),
                          value: undefined,
                          active: filters.unseenOnly,
                          toggle: true,
                          onPress: () => { void triggerHaptic("selection"); filters.setUnseenOnly(!filters.unseenOnly); },
                        };
                      case "favorites":
                        return {
                          icon: (filters.favoritesOnly ? "heart" : "heart-outline") as IconName,
                          label: t("nav.favorites"),
                          value: undefined,
                          active: filters.favoritesOnly,
                          toggle: true,
                          onPress: () => { void triggerHaptic("selection"); filters.setFavoritesOnly(!filters.favoritesOnly); },
                        };
                    }
                  })();
                  return (
                    <View key={facet}>
                      {idx > 0 ? <View layout={{ height: 1, marginHorizontal: 8 }} style={{ background: css(palette.hair) }} /> : null}
                      <Tap
                        label={rowInfo.label}
                        selected={rowInfo.active}
                        onTap={rowInfo.onPress}
                        layout={{ height: 44, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", gap: 10 }}
                      >
                        <SvgIcon name={rowInfo.icon} color={rowInfo.active ? palette.accent : palette.text2} size={17} />
                        <View layout={{ flex: 1 }}>
                          <Label role="body" weight={rowInfo.active ? 600 : 400} oneLine color={rowInfo.active ? palette.accent : palette.text}>
                            {rowInfo.label}
                          </Label>
                        </View>
                        {rowInfo.value ? (
                          <Label role="meta" weight={600} oneLine color={palette.accent}>
                            {rowInfo.value}
                          </Label>
                        ) : null}
                        {rowInfo.toggle ? (
                          rowInfo.active ? <SvgIcon name="check" color={palette.accent} size={16} /> : null
                        ) : (
                          <SvgIcon name="chevron-right" color={palette.text3} size={14} />
                        )}
                      </Tap>
                    </View>
                  );
                })}
              </View>
            ) : null}
            {shown === "shape" ? (
              <>
                <View layout={{ paddingHorizontal: 8, paddingBottom: 6 }}>
                  <Label role="meta" weight={600} oneLine color={palette.text2}>
                    {t("filter.shape")}
                  </Label>
                </View>
                {SHAPE_OPTIONS.map((opt, idx) => {
                  const active = filters.shape === opt.value;
                  return (
                    <View key={opt.labelKey}>
                      {idx > 0 ? <View layout={{ height: 1, marginHorizontal: 8 }} style={{ background: css(palette.hair) }} /> : null}
                      <Tap
                        label={t(opt.labelKey)}
                        selected={active}
                        onTap={() => { void triggerHaptic("selection"); filters.setShape(opt.value); onClose(); }}
                        layout={{ height: 44, paddingHorizontal: 10, flexDirection: "row", alignItems: "center" }}
                      >
                        <View layout={{ flex: 1 }}>
                          <Label role="body" weight={active ? 600 : 400} oneLine color={active ? palette.accent : palette.text}>
                            {t(opt.labelKey)}
                          </Label>
                        </View>
                        {active ? <SvgIcon name="check" color={palette.accent} size={16} /> : null}
                      </Tap>
                    </View>
                  );
                })}
              </>
            ) : null}

            {shown === "rating" ? (
              <View>
                <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingHorizontal: 6, paddingBottom: 8 }}>
                  <Label role="meta" weight={600} oneLine color={palette.text2}>
                    {t("filter.rating")}
                  </Label>
                  {filters.rating.mode !== "any" ? (
                    <Tap
                      label={t("wall.any_rating")}
                      onTap={() => { void triggerHaptic("selection"); filters.setRating({ mode: "any" }); onClose(); }}
                      layout={{ height: 36, paddingHorizontal: 12, justifyContent: "center" }}
                      style={{ cornerRadius: 18, background: css(palette.ctl) }}
                    >
                      <Label role="meta" weight={600} oneLine color={palette.accent}>{t("filter.any")}</Label>
                    </Tap>
                  ) : null}
                </View>
                <View layout={{ flexDirection: "row", padding: 3, marginBottom: 8 }} style={{ cornerRadius: 12, background: css(palette.ctl) }}>
                  {(["min", "exact"] as const).map((tabKey) => {
                    const selected = ratingTab === tabKey;
                    return (
                      <Tap
                        key={tabKey}
                        label={t(tabKey === "min" ? "wall.at_least" : "wall.exactly")}
                        selected={selected}
                        onTap={() => { void triggerHaptic("selection"); setRatingTab(tabKey); }}
                        layout={{ flex: 1, height: 36, justifyContent: "center", alignItems: "center" }}
                        style={{ cornerRadius: 9, background: selected ? css(palette.panel) : "transparent" }}
                      >
                        <Label role="meta" weight={selected ? 600 : 500} oneLine color={selected ? palette.text : palette.text2}>
                          {t(tabKey === "min" ? "wall.at_least" : "wall.exactly")}
                        </Label>
                      </Tap>
                    );
                  })}
                </View>
                <Tap
                  label={t("wall.any_rating")}
                  selected={filters.rating.mode === "any"}
                  onTap={() => { void triggerHaptic("selection"); filters.setRating({ mode: "any" }); onClose(); }}
                  layout={{ height: 44, paddingHorizontal: 10, flexDirection: "row", alignItems: "center" }}
                >
                  <View layout={{ flex: 1 }}>
                    <Label role="body" weight={filters.rating.mode === "any" ? 600 : 400} oneLine color={filters.rating.mode === "any" ? palette.accent : palette.text}>
                      {t("wall.any_rating")}
                    </Label>
                  </View>
                  {filters.rating.mode === "any" ? <SvgIcon name="check" color={palette.accent} size={16} /> : null}
                </Tap>
                {(ratingTab === "min" ? RATING_MIN_CHOICES : RATING_EXACT_CHOICES).map((stars) => {
                  const active = filters.rating.mode === ratingTab && filters.rating.stars === stars;
                  const label = ratingTab === "min"
                    ? t("wall.stars_at_least", { count: stars })
                    : stars === 0
                      ? t("wall.unrated")
                      : t("wall.stars_exactly", { count: stars });
                  return (
                    <View key={`${ratingTab}:${stars}`}>
                      <View layout={{ height: 1, marginHorizontal: 8 }} style={{ background: css(palette.hair) }} />
                      <Tap
                        label={label}
                        selected={active}
                        onTap={() => {
                          void triggerHaptic("selection");
                          filters.setRating(ratingTab === "min" ? { mode: "min", stars: stars as 1 | 2 | 3 | 4 | 5 } : { mode: "exact", stars });
                          onClose();
                        }}
                        layout={{ height: 44, paddingHorizontal: 10, flexDirection: "row", alignItems: "center" }}
                      >
                        <View layout={{ flex: 1 }}>
                          <Label role="body" weight={active ? 600 : 400} oneLine color={active ? palette.accent : palette.text}>
                            {label}
                          </Label>
                        </View>
                        {active ? <SvgIcon name="check" color={palette.accent} size={16} /> : null}
                      </Tap>
                    </View>
                  );
                })}
              </View>
            ) : null}

            {shown === "type" ? (
              <View>
                <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingHorizontal: 4, paddingBottom: 8 }}>
                  <Label role="meta" weight={600} oneLine color={palette.text2}>
                    {t("wall.types_and_formats")}
                  </Label>
                  {draftKinds.length > 0 || draftFormats.length > 0 ? (
                    <Tap
                      label={t("wall.reset_types")}
                      onTap={() => { void triggerHaptic("selection"); setDraftKinds([]); setDraftFormats([]); }}
                      layout={{ height: 34, paddingHorizontal: 10, justifyContent: "center" }}
                      style={{ cornerRadius: 17, background: css(palette.ctl) }}
                    >
                      <Label role="meta" weight={600} oneLine color={palette.text2}>{t("common.reset")}</Label>
                    </Tap>
                  ) : null}
                </View>
                <View layout={{ flexDirection: "row", flexWrap: "wrap", marginBottom: 8 }}>
                  {ALL_KINDS.map((k) => {
                    const selected = draftKinds.includes(k);
                    return (
                      <Tap
                        key={k}
                        label={kindLabel(t, k)}
                        selected={selected}
                        onTap={() => toggleDraftKind(k)}
                        layout={{ width: "50%", height: 44, paddingHorizontal: 8, flexDirection: "row", alignItems: "center" }}
                        style={{ cornerRadius: 10, background: selected ? css(palette.accentSoft) : "transparent" }}
                      >
                        <View
                          layout={{ width: 20, height: 20, marginRight: 8, justifyContent: "center", alignItems: "center", borderWidth: selected ? 0 : 1.5 }}
                          style={{ cornerRadius: 5, background: selected ? css(palette.accent) : undefined, borderColor: css(withAlpha(palette.text3, 0.55)) }}
                        >
                          {selected ? <SvgIcon name="check" color={palette.onAccent} size={12} /> : null}
                        </View>
                        <Label role="meta" weight={selected ? 600 : 500} oneLine color={selected ? palette.accent : palette.text}>
                          {kindLabel(t, k)}
                        </Label>
                      </Tap>
                    );
                  })}
                </View>
                <View layout={{ height: 1, marginVertical: 4 }} style={{ background: css(palette.hair) }} />
                <View layout={{ paddingHorizontal: 4, paddingTop: 6, paddingBottom: 6 }}>
                  <Label role="meta" weight={600} oneLine color={palette.text3}>
                    {t("settings.extensions")}
                  </Label>
                </View>
                <View layout={{ flexDirection: "row", flexWrap: "wrap" }}>
                  {extOptions.map((ext) => {
                    const selected = draftFormats.includes(ext);
                    return (
                      <Tap
                        key={ext}
                        label={ext.toUpperCase()}
                        selected={selected}
                        onTap={() => toggleDraftFormat(ext)}
                        layout={{ height: 36, paddingHorizontal: 10, marginRight: 6, marginBottom: 6, justifyContent: "center", borderWidth: 1 }}
                        style={{
                          cornerRadius: 10,
                          background: selected ? css(palette.accentSoft) : css(palette.ctl),
                          borderColor: selected ? css(palette.accent) : css(palette.hair),
                        }}
                      >
                        <Label role="meta" weight={selected ? 600 : 500} oneLine color={selected ? palette.accent : palette.text}>
                          {ext.toUpperCase()}
                        </Label>
                      </Tap>
                    );
                  })}
                </View>
                <View layout={{ flexDirection: "row", justifyContent: "flex-end", marginTop: 10, gap: 8 }}>
                  <Tap
                    label={t("common.cancel")}
                    onTap={onClose}
                    layout={{ height: 44, paddingHorizontal: 16, justifyContent: "center" }}
                    style={{ cornerRadius: 12, background: css(palette.ctl) }}
                  >
                    <Label role="meta" weight={600} oneLine color={palette.text2}>{t("common.cancel")}</Label>
                  </Tap>
                  <Tap
                    label={t("common.apply")}
                    onTap={applyTypes}
                    layout={{ height: 44, paddingHorizontal: 18, justifyContent: "center" }}
                    style={{ cornerRadius: 12, background: css(palette.accentFill) }}
                  >
                    <Label role="meta" weight={600} oneLine color={palette.onAccent}>{t("common.apply")}</Label>
                  </Tap>
                </View>
              </View>
            ) : null}

            {shown === "color" ? (
              <View layout={{ padding: 2 }}>
                <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingHorizontal: 6, paddingBottom: 10 }}>
                  <Label role="meta" weight={600} oneLine color={palette.text2}>
                    {t("wall.filter_by_color")}
                  </Label>
                  {colorFamily !== null ? (
                    <Tap
                      label={t("wall.any_color")}
                      onTap={() => { void triggerHaptic("selection"); onColor(null); onClose(); }}
                      layout={{ height: 44, paddingHorizontal: 14, justifyContent: "center" }}
                      style={{ cornerRadius: 22, background: css(palette.ctl) }}
                    >
                      <Label role="meta" weight={600} oneLine color={palette.accent}>
                        {t("filter.any")}
                      </Label>
                    </Tap>
                  ) : null}
                </View>
                <View layout={{ flexDirection: "row", flexWrap: "wrap" }}>
                  {COLOR_FAMILIES.map((entry) => {
                    const active = colorFamily === entry.id;
                    return (
                      <Tap
                        key={entry.id}
                        label={colorFamilyLabel(entry.id)}
                        selected={active}
                        onTap={() => { void triggerHaptic("selection"); onColor(active ? null : entry.id); onClose(); }}
                        layout={{ width: "33.3%", height: 44, paddingHorizontal: 6, flexDirection: "row", alignItems: "center" }}
                        style={{ cornerRadius: 12, background: active ? css(palette.accentSoft) : undefined }}
                      >
                        <View
                          layout={{ width: 18, height: 18, marginRight: 8, borderWidth: active ? 2 : 1 }}
                          style={{ cornerRadius: 9, background: entry.rgb, borderColor: active ? css(palette.accent) : css(palette.hair) }}
                        />
                        <Label role="meta" weight={active ? 600 : 400} oneLine color={active ? palette.accent : palette.text}>
                          {colorFamilyLabel(entry.id)}
                        </Label>
                      </Tap>
                    );
                  })}
                </View>
              </View>
            ) : null}
    </View>
  );

  return (
    <FrameOverlayPortal active={picker !== null || portalMounted}>
      <AnimatedPresence
        show={picker !== null}
        modal
        from="fade"
        preset="snap"
        exitMs={120}
        layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0 }}
      >
        <OverlayOrigin picker={picker} layoutKey={layoutKey} onOrigin={setOrigin} />
        <Tap label={t("wall.dismiss_filter")} onTap={onClose} layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0 }} style={{ background: "rgba(0, 0, 0, 0.22)" }}>
          <View />
        </Tap>
        <AnimatedPresence
          show={picker !== null}
          from="scaleFromTop"
          preset="snap"
          exitMs={115}
          layout={at === null
            ? { position: "absolute", top: Math.max(topSafe, Math.min(topOffset, frame.height - bottomSafe - 180)), left: frame.contentX + GUTTER, width: Math.max(200, frame.contentW - GUTTER * 2), alignItems: "center" }
            : { position: "absolute", top: at.top, left: at.left, width: at.width }}
        >
          <GlassSurface variant="sheet" radius={22} layout={{ width: "100%", maxWidth: 340, maxHeight: at?.maxHeight ?? availableH, padding: 12, overflow: "hidden" }}>
            {needsScroll ? (
              <ScrollView contentInsetAdjustmentBehavior="never" layout={{ height: maxBodyHeight }} showsVerticalScrollIndicator={false}>
                <ScrollViewContent>
                  {pickerBody}
                </ScrollViewContent>
              </ScrollView>
            ) : pickerBody}
          </GlassSurface>
        </AnimatedPresence>
      </AnimatedPresence>
    </FrameOverlayPortal>
  );
}

/* ---------------------------------------------------------------------------------------
 * Subfolder Strip (132×88 cover cards in horizontal List + expandable multi-column grid)
 * ------------------------------------------------------------------------------------- */

export type SubfolderPresentation = "strip" | "grid" | "collapsed";

const SUBFOLDER_PREF_PREFIX = "studio/subfolders/view/";

export function loadSubfolderPresentation(folderId: string): SubfolderPresentation {
  const raw = storage.getString(SUBFOLDER_PREF_PREFIX + folderId);
  return raw === "grid" || raw === "collapsed" || raw === "strip" ? raw : "strip";
}

export function saveSubfolderPresentation(folderId: string, mode: SubfolderPresentation): void {
  storage.set(SUBFOLDER_PREF_PREFIX + folderId, mode);
}

function SubfolderCoverCard({
  folder,
  cover,
  unread,
  width,
  onOpen,
}: {
  readonly folder: PhoenixFolder;
  readonly cover: PhoenixItem | undefined;
  readonly unread: number;
  readonly width: number;
  readonly onOpen: () => void;
}) {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenixCore();
  const image = cover ?? (folder.coverItemId ? (store.getItem(folder.coverItemId) ?? thumbnailRecord(folder.coverItemId)) : undefined);
  const countText = t("count.files", { count: formatCount(folder.recursiveItemCount) });
  const a11yLabel = `${folder.name}, ${countText}${unread > 0 ? `, ${t("wall.unseen_count", { count: formatCount(unread) })}` : ""}`;

  return (
    <Tap
      pulse
      haptic="selection"
      label={a11yLabel}
      onTap={onOpen}
      layout={{ width, height: SUBFOLDER_CARD_HEIGHT }}
    >
      <View
        layout={{
          width,
          height: SUBFOLDER_CARD_COVER_HEIGHT,
          justifyContent: "center",
          alignItems: "center",
          overflow: "hidden",
          borderWidth: 1,
        }}
        style={{ cornerRadius: 8, background: css(palette.ctl), borderColor: css(palette.hair) }}
      >
        {image === undefined ? (
          <FolderIcon color={palette.text3} size={26} />
        ) : (
          <Thumb item={image} height={SUBFOLDER_CARD_COVER_HEIGHT} cornerRadius={8} badges={false} />
        )}
        {folder.color ? (
          <View
            layout={{ position: "absolute", left: 6, bottom: 6, width: 8, height: 8, borderWidth: 1 }}
            style={{ cornerRadius: 4, background: folder.color, borderColor: css(palette.panel) }}
          />
        ) : null}
        {unread > 0 ? (
          <View
            layout={{ position: "absolute", right: 6, top: 6, paddingHorizontal: 6, paddingVertical: 2 }}
            style={{ cornerRadius: 8, background: "rgba(7, 9, 14, 0.84)" }}
          >
            <Label role="meta" weight={600} oneLine color={{ r: 255, g: 255, b: 255, a: 1 }}>
              {formatCount(unread)}
            </Label>
          </View>
        ) : null}
      </View>
      <View layout={{ height: 20, marginTop: 6, justifyContent: "center" }}>
        <Label role="meta" weight={600} oneLine color={palette.text}>
          {folder.name}
        </Label>
      </View>
      <View layout={{ height: 20, justifyContent: "center" }}>
        <Label role="meta" weight={400} oneLine color={palette.text3}>
          {countText}
        </Label>
      </View>
    </Tap>
  );
}

export interface SubfolderStripProps {
  readonly folders: readonly PhoenixFolder[];
  readonly coverOf: (folder: PhoenixFolder) => PhoenixItem | undefined;
  readonly unreadOf?: (folder: PhoenixFolder) => number;
  readonly onOpen: (folder: PhoenixFolder) => void;
  readonly paddingHorizontal?: number;
  readonly paneWidth?: number;
}

type FolderRows = { child: { folder: PhoenixFolder; cover?: PhoenixItem; unread: number; cardWidth: number } };

/** Horizontal virtualized `List` of cover cards sized cleanly to the outer gutter. */
export function SubfolderStrip({ folders, coverOf, unreadOf, onOpen, paddingHorizontal = GUTTER, paneWidth }: SubfolderStripProps) {
  const open = useRef(onOpen);
  open.current = onOpen;
  const cardWidth = paneWidth && paneWidth > 0 ? subfolderStripCardWidth(paneWidth) : SUBFOLDER_CARD_WIDTH;
  const rows = useMemo<ListItem<FolderRows>[]>(() => folders.map((folder) => ({
    type: "child",
    key: folder.id,
    height: SUBFOLDER_CARD_HEIGHT,
    width: cardWidth + SUBFOLDER_GRID_GAP,
    data: { folder, cover: coverOf(folder), unread: unreadOf ? unreadOf(folder) : (folder.unseenCount ?? 0), cardWidth },
  })), [folders, coverOf, unreadOf, cardWidth]);
  const [source] = useState(() => {
    const list = new ListDataSource<FolderRows>({
      isContentEqualByType: {
        child: (a, b) => a.data.folder === b.data.folder && a.data.cover === b.data.cover && a.data.unread === b.data.unread && a.data.cardWidth === b.data.cardWidth,
      },
    });
    list.replaceData(rows, false);
    return list;
  });
  useEffect(() => { source.replaceData(rows, false); }, [source, rows]);
  const renderers = useMemo<ListRenderers<FolderRows>>(() => ({
    child: ({ item }) => (
      <View layout={{ height: SUBFOLDER_CARD_HEIGHT, width: item.data.cardWidth + SUBFOLDER_GRID_GAP, paddingRight: SUBFOLDER_GRID_GAP }}>
        <SubfolderCoverCard
          folder={item.data.folder}
          cover={item.data.cover}
          unread={item.data.unread}
          width={item.data.cardWidth}
          onOpen={() => open.current(item.data.folder)}
        />
      </View>
    ),
  }), []);
  if (folders.length === 0) return null;
  return (
    <List
      horizontal
      dataSource={source}
      renderers={renderers}
      estimatedItemSize={cardWidth + SUBFOLDER_GRID_GAP}
      contentPadding={{ left: paddingHorizontal, right: paddingHorizontal }}
      showsHorizontalScrollIndicator={false}
      layout={{ height: SUBFOLDER_CARD_HEIGHT }}
    />
  );
}

/** 44pt collapsible section header for Subfolders (`Subfolders · N` + Expand/Collapse). */
export function SubfolderSectionHeader({
  count,
  mode,
  onToggleCollapse,
  onToggleExpand,
}: {
  readonly count: number;
  readonly mode: SubfolderPresentation;
  readonly onToggleCollapse: () => void;
  readonly onToggleExpand: () => void;
}) {
  const t = useT();
  const { palette } = useTheme();
  const collapsed = mode === "collapsed";
  const expanded = mode === "grid";
  return (
    <View layout={{ height: SUBFOLDER_HEADER_HEIGHT, paddingHorizontal: GUTTER, flexDirection: "row", alignItems: "center" }}>
      <Tap
        haptic="selection"
        label={t(collapsed ? "wall.show_subfolders" : "wall.hide_subfolders", { count: formatCount(count) })}
        onTap={onToggleCollapse}
        layout={{ flex: 1, height: 44, flexDirection: "row", alignItems: "center" }}
      >
        <SvgIcon name={collapsed ? "chevron-right" : "chevron-down"} color={palette.text2} size={14} />
        <View layout={{ marginLeft: 8 }}>
          <Label role="meta" weight={600} oneLine color={palette.text2}>
            {`${t("wall.subfolders")} · ${formatCount(count)}`}
          </Label>
        </View>
      </Tap>
      {!collapsed ? (
        <Tap
          haptic="selection"
          label={t(expanded ? "wall.collapse_subfolder_grid" : "wall.expand_subfolder_grid")}
          onTap={onToggleExpand}
          layout={{ height: 44, paddingLeft: 12, justifyContent: "center" }}
        >
          <Label role="meta" weight={600} oneLine color={palette.accent}>
            {t(expanded ? "wall.collapse" : "wall.expand")}
          </Label>
        </Tap>
      ) : null}
    </View>
  );
}

/**
 * Builds parent-list `HeaderRow`s for the Subfolder Strip:
 * - Always a 44pt collapsible header row aligned to the shared 16pt gutter.
 * - In `"strip"` mode: one horizontal `SubfolderStrip` row with cards sized to fit the pane.
 * - In `"grid"` mode: fixed-height multi-column grid rows aligned to the shared 16pt gutter.
 * - In `"collapsed"` mode: only the header row.
 */
export function buildSubfolderHeaderRows({
  folders,
  mode,
  paneWidth,
  coverOf,
  unreadOf,
  onOpen,
  onToggleCollapse,
  onToggleExpand,
}: {
  readonly folders: readonly PhoenixFolder[];
  readonly mode: SubfolderPresentation;
  readonly paneWidth: number;
  readonly coverOf: (folder: PhoenixFolder) => PhoenixItem | undefined;
  readonly unreadOf?: (folder: PhoenixFolder) => number;
  readonly onOpen: (folder: PhoenixFolder) => void;
  readonly onToggleCollapse: () => void;
  readonly onToggleExpand: () => void;
}): HeaderRow[] {
  if (folders.length === 0) return [];
  const rows: HeaderRow[] = [
    {
      key: `subfolders-header:${mode}:${folders.length}`,
      height: SUBFOLDER_HEADER_HEIGHT,
      node: (
        <SubfolderSectionHeader
          count={folders.length}
          mode={mode}
          onToggleCollapse={onToggleCollapse}
          onToggleExpand={onToggleExpand}
        />
      ),
    },
  ];
  if (mode === "collapsed") return rows;
  if (mode === "strip") {
    rows.push({
      key: `subfolders-strip:${folders.length}`,
      height: SUBFOLDER_CARD_HEIGHT + 8,
      align: "start",
      node: (
        <View layout={{ height: SUBFOLDER_CARD_HEIGHT + 8 }}>
          <SubfolderStrip
            folders={folders}
            coverOf={coverOf}
            unreadOf={unreadOf}
            onOpen={onOpen}
            paddingHorizontal={GUTTER}
            paneWidth={paneWidth}
          />
        </View>
      ),
    });
    return rows;
  }
  const cols = subfolderGridColumns(paneWidth);
  const cardWidth = Math.max(100, Math.floor((paneWidth - GUTTER * 2 - SUBFOLDER_GRID_GAP * (cols - 1)) / cols));
  const rowHeight = SUBFOLDER_CARD_HEIGHT + SUBFOLDER_GRID_GAP;
  for (let i = 0; i < folders.length; i += cols) {
    const chunk = folders.slice(i, i + cols);
    rows.push({
      key: `subfolders-grid:${cols}:${chunk[0]!.id}`,
      height: rowHeight,
      align: "start",
      node: (
        <View layout={{ height: rowHeight, paddingHorizontal: GUTTER, paddingBottom: SUBFOLDER_GRID_GAP, flexDirection: "row" }}>
          {chunk.map((folder, idx) => (
            <View key={folder.id} layout={{ marginLeft: idx === 0 ? 0 : SUBFOLDER_GRID_GAP }}>
              <SubfolderCoverCard
                folder={folder}
                cover={coverOf(folder)}
                unread={unreadOf ? unreadOf(folder) : (folder.unseenCount ?? 0)}
                width={cardWidth}
                onOpen={() => onOpen(folder)}
              />
            </View>
          ))}
        </View>
      ),
    });
  }
  return rows;
}
