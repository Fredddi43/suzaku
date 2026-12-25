// Display Options: solid sheet / wide popover with Layout switcher (Justified | Grid | Masonry | List),
// column density − / N / + stepper (2..5 compact, 3..8 wide), independent Sort Key + Asc/Desc direction,
// Show Names, Show Meta/Dimensions, Show Extension, Show Badges, Include Subfolders, Show Subfolder Strip.

import { type ReactNode } from "react";
import { useT, type TranslationKey } from "../../i18n/index.ts";
import { ScrollView, ScrollViewContent, View, useSafeAreaInsets } from "nitro-ui-renderer";
import { useNavigation, type StackNavigationProp } from "nitro-ui-navigation";
import {
  DISPLAY_MODES,
  MAX_COMPACT_COLUMNS,
  MAX_WIDE_COLUMNS,
  MIN_COMPACT_COLUMNS,
  MIN_WIDE_COLUMNS,
  SORT_KEYS,
  THUMBNAIL_ASPECTS,
  defaultDirectionForSort,
  type DisplayMode,
} from "../logic.ts";
import { Label, Tap, Toggle, css, useTheme, useViewportWidth, type SuzakuPalette } from "../kit.tsx";
import { useTextSize } from "../accessibility.ts";
import { SvgIcon } from "../icons.tsx";
import { SlidingIndicator } from "../motion.tsx";
import { useSheetDragGestures, useSheetSurfaceTransparent } from "../chrome/ContentSheet.tsx";
import { usePanelScrollViewEdge } from "../chrome/PanelScrollEdge.tsx";
import { triggerHaptic } from "../nativeBridge.ts";
import type { RootRoutes } from "../routes.ts";
import { usePhoenix } from "../store.tsx";
import type { SortKey } from "../studioContracts.ts";
import { Menu } from "./ToolSheet.tsx";

const MODE_LABEL_KEYS: Record<DisplayMode, TranslationKey> = {
  justified: "layout.justified",
  uniform: "layout.grid",
  masonry: "display.masonry",
  list: "layout.list",
};

/** Tiny drawn preview of each view type (no emoji, no assets). */
function ModeIcon({ mode, color }: { readonly mode: DisplayMode; readonly color: string }) {
  const bar = (w: number, h: number, key: number) => (
    <View key={key} layout={{ width: w, height: h, marginRight: 2, marginBottom: 2 }} style={{ cornerRadius: 1.5, background: color }} />
  );
  const rows = (...lines: readonly (readonly [number, number][])[]) =>
    lines.map((line, i) => (
      <View key={i} layout={{ flexDirection: "row" }}>
        {line.map(([w, h], j) => bar(w, h, j))}
      </View>
    ));
  return (
    <View layout={{ width: 20, height: 16, flexDirection: "row" }}>
      {mode === "justified" ? <View>{rows([[4, 6], [12, 6]], [[12, 6], [4, 6]])}</View> : null}
      {mode === "uniform" ? <View>{rows([[4, 4], [4, 4], [4, 4]], [[4, 4], [4, 4], [4, 4]], [[4, 4], [4, 4], [4, 4]])}</View> : null}
      {mode === "masonry" ? <View layout={{ flexDirection: "row" }}><View>{[bar(8, 4, 0), bar(8, 8, 1)]}</View><View>{[bar(8, 8, 0), bar(8, 4, 1)]}</View></View> : null}
      {mode === "list" ? <View>{[bar(18, 3, 0), bar(18, 3, 1), bar(18, 3, 2)]}</View> : null}
    </View>
  );
}

/** Segments already have a track. Only plain rows need a card behind them. */
function Group({ title, children, card = false }: { readonly title?: string; readonly children: ReactNode; readonly card?: boolean }) {
  const { palette } = useTheme();
  return (
    <View layout={{ paddingTop: 16 }}>
      {title ? (
        <View layout={{ paddingHorizontal: 4, paddingBottom: 8 }}>
          <Label role="meta" weight={600} oneLine color={palette.text2}>
            {title}
          </Label>
        </View>
      ) : null}
      {card ? (
        <View layout={{ paddingHorizontal: 14, paddingVertical: 4 }} style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.panel) }}>
          {children}
        </View>
      ) : children}
    </View>
  );
}

function RowHairline() {
  const { palette } = useTheme();
  return <View layout={{ height: 1 }} style={{ background: css(palette.hair) }} />;
}

export function OptionPill({ label, selected, onTap, flex, palette, last = false }: {
  readonly label: string;
  readonly selected: boolean;
  readonly onTap: () => void;
  readonly flex?: number;
  readonly palette: SuzakuPalette;
  readonly last?: boolean;
}) {
  return (
    <Tap
      label={label}
      selected={selected}
      haptic="selection"
      onTap={onTap}
      layout={{ height: 40, paddingHorizontal: 6, justifyContent: "center", alignItems: "center", flex, marginRight: last ? 0 : 4, flexShrink: flex === undefined ? 0 : 1 }}
      style={{ cornerRadius: 12, background: selected ? css(palette.panel) : "transparent" }}
    >
      <Label role="meta" weight={selected ? 600 : 500} oneLine align="center" color={selected ? palette.accent : palette.text2}>
        {label}
      </Label>
    </Tap>
  );
}

function SwitchRow({
  label,
  value,
  disabled = false,
  divider = false,
  onChange,
}: {
  readonly label: string;
  readonly value: boolean;
  readonly disabled?: boolean;
  readonly divider?: boolean;
  readonly onChange: (value: boolean) => void;
}) {
  const { palette } = useTheme();
  return (
    <View>
      {divider ? <RowHairline /> : null}
      <View layout={{ minHeight: 46, flexDirection: "row", alignItems: "center" }} style={{ opacity: disabled ? 0.45 : 1 }}>
        <View layout={{ flex: 1, paddingRight: 12 }}>
          <Label role="body" lines={2} color={palette.text}>
            {label}
          </Label>
        </View>
        <Toggle label={label} value={value} onChange={(next) => { if (!disabled) onChange(next); }} />
      </View>
    </View>
  );
}

export interface DisplayOptionsProps {
  /** Provided when rendered inside ContentSheet (already bounded to AppFrame's content rect). */
  readonly sheetWidth?: number;
  readonly inFolder?: boolean;
  readonly onClose?: () => void;
}

export function DisplayOptionsScreen({ sheetWidth, inFolder = true, onClose }: DisplayOptionsProps = {}) {
  const t = useT();
  const { mode: themeMode, palette } = useTheme();
  const selectedSegmentBg = themeMode === "dark" ? "#3A3A3F" : "#FFFFFF";
  const insets = useSafeAreaInsets();
  const viewportWidth = useViewportWidth();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const store = usePhoenix();
  const { studioPrefs, setStudioPrefs, sortSpec, setSortSpec } = store;
  const {
    displayMode,
    compactColumns,
    wideColumns,
    aspect,
    showNames,
    showMeta,
    showExtension,
    showBadges,
    includeSubfolders,
    showSubfolderStrip,
  } = studioPrefs;

  const isWide = viewportWidth >= 744;
  const activeColumns = isWide ? wideColumns : compactColumns;
  const minCols = isWide ? MIN_WIDE_COLUMNS : MIN_COMPACT_COLUMNS;
  const maxCols = isWide ? MAX_WIDE_COLUMNS : MAX_COMPACT_COLUMNS;
  const setActiveColumns = (next: number) => {
    const clamped = Math.max(minCols, Math.min(maxCols, next));
    setStudioPrefs(isWide ? { wideColumns: clamped } : { compactColumns: clamped });
  };

  const showAspect = displayMode === "uniform";
  const inSheet = sheetWidth !== undefined;
  const headerWidth = inSheet ? sheetWidth : Math.min(600, Math.max(240, viewportWidth - insets.left - insets.right));
  const contentWidth = inSheet ? sheetWidth : Math.min(600, Math.max(240, viewportWidth));
  const innerCardWidth = Math.max(200, contentWidth - 32);
  const modeIndex = Math.max(0, DISPLAY_MODES.findIndex((m) => m.id === displayMode));
  const modeSlotW = (innerCardWidth - 6) / DISPLAY_MODES.length;
  const close = onClose ?? (() => navigation.goBack());
  const stackedModes = useTextSize(13, true) >= 16 && modeSlotW < 120;
  const headerDrag = useSheetDragGestures();

  const availableSortKeys = (inFolder && !includeSubfolders) || sortSpec.key === "manual"
    ? SORT_KEYS
    : SORT_KEYS.filter((entry) => entry.key !== "manual");
  const currentSortLabel = t(SORT_KEYS.find((entry) => entry.key === sortSpec.key)?.labelKey ?? "display.sort_date_created");

  const pickSortKey = (label: string) => {
    const match = availableSortKeys.find((entry) => t(entry.labelKey) === label);
    if (!match) return;
    const key: SortKey = match.key;
    if (key === "random") {
      setSortSpec({ key: "random", direction: "asc", seed: (Date.now() ^ Math.floor(Math.random() * 0xffffffff)) >>> 0 });
    } else if (key === sortSpec.key) {
      setSortSpec({ key, direction: sortSpec.direction });
    } else {
      setSortSpec({ key, direction: defaultDirectionForSort(key) });
    }
  };

  const glassBackground = useSheetSurfaceTransparent(inSheet);
  const scrollEdge = usePanelScrollViewEdge([displayMode, sortSpec.key, showAspect, stackedModes, contentWidth]);
  return (
    <View layout={{ flex: 1, paddingTop: inSheet ? 0 : Math.max(insets.top + 8, 18) }} style={{ background: glassBackground ? "transparent" : css(palette.bg) }}>
      <View
        layout={{ alignItems: "center", paddingLeft: inSheet ? 0 : insets.left, paddingRight: inSheet ? 0 : insets.right }}
        gestureRecognizers={inSheet ? headerDrag : undefined}
      >
        <View layout={{ width: headerWidth, flexDirection: "row", alignItems: "center", paddingHorizontal: 16, height: 50 }}>
          <View layout={{ minWidth: 56 }} />
          <View layout={{ flex: 1, alignItems: "center" }}>
            <Label role="title" weight={600} oneLine align="center" color={palette.text}>
              {t("toolbar.display")}
            </Label>
          </View>
          <Tap
            pulse
            haptic="light"
            label={t("common.done")}
            onTap={close}
            layout={{ minWidth: 56, height: 44, flexShrink: 0, justifyContent: "center", alignItems: "flex-end" }}
          >
            <Label role="body" weight={600} oneLine color={palette.accent}>{t("common.done")}</Label>
          </Tap>
        </View>
      </View>
      <View layout={{ height: 1 }} style={{ background: css(palette.hair) }} />
      <ScrollView
        ref={scrollEdge.scrollRef}
        contentInsetAdjustmentBehavior="never"
        onScroll={scrollEdge.onScroll}
        layout={{ flex: 1 }}
      >
        <ScrollViewContent ref={scrollEdge.contentRef} layout={{ alignItems: "center", paddingBottom: Math.max(40, insets.bottom + 24) }}>
          <View layout={{ width: contentWidth, paddingHorizontal: 16 }}>
            <Group title={t("settings.layout")}>
              {stackedModes ? (
                <View layout={{ padding: 3 }} style={{ cornerRadius: 14, cornerCurve: "continuous", background: css(palette.ctl) }}>
                  {DISPLAY_MODES.map((mode) => {
                    const selected = displayMode === mode.id;
                    const label = t(MODE_LABEL_KEYS[mode.id]);
                    return (
                      <Tap
                        key={mode.id}
                        label={label}
                        selected={selected}
                        onTap={() => { void triggerHaptic("selection"); setStudioPrefs({ displayMode: mode.id }); }}
                        layout={{ minHeight: 46, flexDirection: "row", alignItems: "center", paddingHorizontal: 12 }}
                        style={{ cornerRadius: 11, background: selected ? selectedSegmentBg : "transparent" }}
                      >
                        <ModeIcon mode={mode.id} color={css(selected ? palette.accent : palette.text2)} />
                        <View layout={{ flex: 1, marginLeft: 12 }}>
                          <Label role="body" weight={selected ? 600 : 500} color={selected ? palette.text : palette.text2}>
                            {label}
                          </Label>
                        </View>
                      </Tap>
                    );
                  })}
                </View>
              ) : (
                <View layout={{ minHeight: 54, padding: 3, flexDirection: "row", alignItems: "center" }} style={{ cornerRadius: 14, cornerCurve: "continuous", background: css(palette.ctl) }}>
                  <SlidingIndicator
                    index={modeIndex}
                    step={modeSlotW}
                    axis="x"
                    width={modeSlotW}
                    height={48}
                    cornerRadius={11}
                    background={selectedSegmentBg}
                    insetX={3}
                    insetY={3}
                  />
                  {DISPLAY_MODES.map((mode) => {
                    const selected = displayMode === mode.id;
                    const label = t(MODE_LABEL_KEYS[mode.id]);
                    return (
                      <Tap
                        key={mode.id}
                        label={label}
                        selected={selected}
                        onTap={() => { void triggerHaptic("selection"); setStudioPrefs({ displayMode: mode.id }); }}
                        layout={{ flex: 1, minHeight: 48, justifyContent: "center", alignItems: "center" }}
                      >
                        <ModeIcon mode={mode.id} color={css(selected ? palette.accent : palette.text2)} />
                        <Label role="meta" weight={selected ? 600 : 500} oneLine align="center" color={selected ? palette.text : palette.text2} marginTop={3}>
                          {label}
                        </Label>
                      </Tap>
                    );
                  })}
                </View>
              )}
            </Group>

            {displayMode !== "list" ? (
              <Group card>
                <View layout={{ minHeight: 48, flexDirection: "row", alignItems: "center", justifyContent: "space-between" }}>
                  <View layout={{ flexDirection: "row", alignItems: "center", gap: 6, flex: 1 }}>
                    <Label role="body" weight={500} oneLine color={palette.text}>
                      {t("display.columns")}
                    </Label>
                    {isWide ? (
                      <Label role="meta" oneLine color={palette.text3}>
                        {t("display.wide")}
                      </Label>
                    ) : null}
                  </View>
                  <View
                    layout={{ width: 132, height: 36, flexDirection: "row", alignItems: "center", justifyContent: "space-between" }}
                    style={{ cornerRadius: 18, background: css(palette.ctl) }}
                  >
                    <Tap
                      label={t("display.fewer_columns")}
                      disabled={activeColumns <= minCols}
                      haptic="selection"
                      onTap={() => setActiveColumns(activeColumns - 1)}
                      layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
                      style={{ opacity: activeColumns <= minCols ? 0.35 : 1 }}
                    >
                      <SvgIcon name="minus" color={palette.text} size={15} />
                    </Tap>
                    <View layout={{ width: 40, alignItems: "center", justifyContent: "center" }}>
                      <Label role="title" weight={600} oneLine align="center" color={palette.text}>
                        {String(activeColumns)}
                      </Label>
                    </View>
                    <Tap
                      label={t("display.more_columns")}
                      disabled={activeColumns >= maxCols}
                      haptic="selection"
                      onTap={() => setActiveColumns(activeColumns + 1)}
                      layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
                      style={{ opacity: activeColumns >= maxCols ? 0.35 : 1 }}
                    >
                      <SvgIcon name="plus" color={palette.text} size={15} />
                    </Tap>
                  </View>
                </View>
              </Group>
            ) : null}

            <Group title={t("display.sort")} card>
              <Menu
                title={t("display.sort_files_by")}
                choices={availableSortKeys.map((e) => t(e.labelKey))}
                selected={currentSortLabel}
                onPick={pickSortKey}
                layout={{ minHeight: 46, flexDirection: "row", alignItems: "center" }}
              >
                <View layout={{ flex: 1 }}>
                  <Label role="body" color={palette.text}>{t("display.sort_by")}</Label>
                </View>
                <Label role="meta" weight={500} oneLine color={palette.text2}>{currentSortLabel}</Label>
                <View layout={{ marginLeft: 6 }}>
                  <SvgIcon name="chevron-right" size={14} color={palette.text3} />
                </View>
              </Menu>
              {sortSpec.key !== "random" ? (
                <>
                  <RowHairline />
                  <View layout={{ minHeight: 48, flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingVertical: 4 }}>
                    <Label role="body" color={palette.text}>{t("display.direction")}</Label>
                    <View layout={{ flexDirection: "row", alignItems: "center", paddingHorizontal: 3, gap: 2 }} style={{ cornerRadius: 12, background: css(palette.ctl) }}>
                      {(["asc", "desc"] as const).map((dir) => {
                        const selected = sortSpec.direction === dir;
                        const label = dir === "asc" ? `${t("sort.ascending")} ↑` : `${t("sort.descending")} ↓`;
                        const shortLabel = t(dir === "asc" ? "display.ascending_short" : "display.descending_short");
                        return (
                          <Tap
                            key={dir}
                            label={label}
                            selected={selected}
                            haptic="selection"
                            onTap={() => setSortSpec({ ...sortSpec, direction: dir })}
                            layout={{ height: 44, justifyContent: "center", alignItems: "center" }}
                          >
                            <View
                              layout={{ height: 34, paddingHorizontal: 11, justifyContent: "center", alignItems: "center" }}
                              style={{ cornerRadius: 9, background: selected ? selectedSegmentBg : "transparent" }}
                            >
                              <Label role="meta" weight={selected ? 600 : 500} oneLine color={selected ? palette.accent : palette.text2}>
                                {shortLabel}
                              </Label>
                            </View>
                          </Tap>
                        );
                      })}
                    </View>
                  </View>
                </>
              ) : (
                <>
                  <RowHairline />
                  <Tap
                    label={t("display.reshuffle_random_order")}
                    haptic="selection"
                    onTap={() => setSortSpec({ key: "random", direction: "asc", seed: (Date.now() ^ Math.floor(Math.random() * 0xffffffff)) >>> 0 })}
                    layout={{ minHeight: 46, flexDirection: "row", alignItems: "center" }}
                  >
                    <SvgIcon name="sync" size={16} color={palette.accent} />
                    <View layout={{ marginLeft: 10 }}>
                      <Label role="meta" weight={600} color={palette.accent}>{t("display.reshuffle_order")}</Label>
                    </View>
                  </Tap>
                </>
              )}
            </Group>

            {showAspect ? (
              <Group title={t("display.thumbnail_crop")}>
                <View layout={{ flexDirection: "row", padding: 3 }} style={{ cornerRadius: 14, cornerCurve: "continuous", background: css(palette.ctl) }}>
                  {THUMBNAIL_ASPECTS.map((entry, i) => (
                    <OptionPill
                      key={entry.id}
                      flex={1}
                      last={i === THUMBNAIL_ASPECTS.length - 1}
                      palette={palette}
                      label={entry.labelKey ? t(entry.labelKey) : entry.label}
                      selected={aspect === entry.id}
                      onTap={() => setStudioPrefs({ aspect: entry.id })}
                    />
                  ))}
                </View>
              </Group>
            ) : null}

            {displayMode !== "list" ? (
              <Group title={t("display.show_on_cards")} card>
                <SwitchRow label={t("display.show_names")} value={showNames} onChange={(value) => setStudioPrefs({ showNames: value })} />
                <SwitchRow divider label={t("display.show_meta")} value={showMeta} onChange={(value) => setStudioPrefs({ showMeta: value })} />
                <SwitchRow divider label={t("display.show_extension")} value={showExtension} onChange={(value) => setStudioPrefs({ showExtension: value })} />
                <SwitchRow divider label={t("display.show_badges")} value={showBadges} onChange={(value) => setStudioPrefs({ showBadges: value })} />
              </Group>
            ) : null}

            <Group title={t("nav.folders")} card>
              <SwitchRow
                label={t("display.include_subfolders")}
                value={includeSubfolders}
                disabled={!inFolder}
                onChange={(value) => setStudioPrefs({ includeSubfolders: value })}
              />
              <SwitchRow
                divider
                label={t("display.show_subfolder_strip")}
                value={showSubfolderStrip}
                onChange={(value) => setStudioPrefs({ showSubfolderStrip: value })}
              />
            </Group>
          </View>
        </ScrollViewContent>
      </ScrollView>
    </View>
  );
}
