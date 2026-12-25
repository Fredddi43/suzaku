import {EditedFrame} from "./EditedFrame.tsx";
// Suzaku design system: theme hook, gestures, type roles, glass chrome, thumbnails, stars,
// swatches and the small reusable pieces every screen builds from.
//
import { useThemeChoice } from "./workspace/preferences.tsx";
import { memo, useCallback, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { isLiquidGlassSupported, LiquidGlassContainerView, LiquidGlassView } from "nitro-ui-glass";
import {
  GestureRecognizerState,
  Image,
  LongPressGestureRecognizer,
  ScrollView,
  ScrollViewContent,
  TapGestureRecognizer,
  Text,
  View,
  useColorScheme,
  useRootContext,
  useSafeAreaInsets,
  type FontWeight,
  type ViewProps,
  type ViewRef,
} from "nitro-ui-renderer";
import {
  MOBILE_TYPE_SCALE,
  themeFor,
  toCss,
  DARKROOM,
  resolveTheme,
  type GlassTokens,
  type Palette,
  type RGBA,
  type ThemeMode,
  type TypeRole,
} from "../theme.ts";
import { useAccessibility, useTextSize } from "./accessibility.ts";
import { clockTime, configureButton, pickDocumentFile, pickPhotoOrVideo, triggerHaptic, type HapticStyle, type PickedFile } from "./nativeBridge.ts";
import { AnimatedPresence, pulseScale, runSpring } from "./motion.tsx";
import { demoImageFor } from "./demoImages.ts";
import { SvgIcon, type IconName } from "./icons.tsx";
import { isFavourite, type ColorFamily } from "./logic.ts";
import { getActiveLocale, resolveSystemLocale, tr, useT, type TranslationKey } from "../i18n/index.ts";
import { formatBytes, isPsdExtension, isRawExtension, type PaletteSwatch, type PhoenixItem } from "./protocol.ts";
import { useMediaClient, usePhoenixCore } from "./store.tsx";
import { SolidControls, useChromePrefs, useFrameTone } from "./chrome/ChromeContext.tsx";
import { resolveGlassMaterial, type GlassVariant } from "./chrome/glassMaterial.ts";

/* ---------------------------------------------------------------------------------------
 * Theme
 * ------------------------------------------------------------------------------------- */

export type SuzakuPalette = Palette;
export interface SuzakuTheme {
  readonly mode: ThemeMode;
  readonly palette: SuzakuPalette;
  readonly glass: GlassTokens;
}

/** Width used when the root view has not been laid out yet (iPhone 16 Pro class). */
const FALLBACK_VIEWPORT_WIDTH = 390;
const FALLBACK_VIEWPORT_HEIGHT = 844;

/**
 * Current width of the NitroUI root view in points. Re-reads on resize and on safe-area
 * changes (rotation, split view) so pixel-exact layouts such as the media grid stay correct.
 */
export function useViewportWidth(): number {
  const controller = useRootContext();
  const read = useCallback(() => {
    const width = controller.view.getFrame().width;
    return width > 0 ? Math.round(width) : FALLBACK_VIEWPORT_WIDTH;
  }, [controller]);
  const [width, setWidth] = useState(read);
  useEffect(() => {
    const update = () => setWidth(read());
    update();
    const insets = controller.addOnSafeAreaInsetsChangedListener(update);
    const size = controller.addOnSizeChangedListener(update);
    return () => {
      insets.remove();
      size.remove();
    };
  }, [controller, read]);
  return width;
}

/** Current height of the NitroUI root view in points (sheets size themselves from it). */
export function useViewportHeight(): number {
  const controller = useRootContext();
  const read = useCallback(() => {
    const height = controller.view.getFrame().height;
    return height > 0 ? Math.round(height) : FALLBACK_VIEWPORT_HEIGHT;
  }, [controller]);
  const [height, setHeight] = useState(read);
  useEffect(() => {
    const update = () => setHeight(read());
    update();
    const insets = controller.addOnSafeAreaInsetsChangedListener(update);
    const size = controller.addOnSizeChangedListener(update);
    return () => {
      insets.remove();
      size.remove();
    };
  }, [controller, read]);
  return height;
}

export { SvgIcon, type IconName };

/** Root viewport dimensions plus all four safe-area insets (including asymmetrical foldable cutouts). */
export function useSafeFrame() {
  const width = useViewportWidth();
  const height = useViewportHeight();
  const insets = useSafeAreaInsets();
  const top = Math.max(insets.top, 8);
  const bottom = Math.max(insets.bottom, 8);
  const left = insets.left;
  const right = insets.right;
  const safeWidth = Math.max(240, width - left - right);
  return { width, height, insets, top, bottom, left, right, safeWidth };
}

export const darkroomPalette = { ...themeFor("dark").palette, bg: DARKROOM.canvas, text: DARKROOM.text, text2: DARKROOM.secondary };

export function useTheme(): SuzakuTheme {
  const scheme = useColorScheme();
  return resolveTheme(useThemeChoice(), scheme === "dark" ? "dark" : "light");
}

export const css = (color: RGBA): string => toCss(color);
export const withAlpha = (color: RGBA, a: number): RGBA => ({ ...color, a });


/* ---------------------------------------------------------------------------------------
 * Gestures
 * ------------------------------------------------------------------------------------- */

/** Stable tap (+ optional long-press) recognisers that always call the latest handlers. */
export function useGestures(onTap: () => void, onLongPress?: () => void) {
  const tap = useRef(onTap);
  tap.current = onTap;
  const long = useRef(onLongPress);
  long.current = onLongPress;
  const hasLong = onLongPress !== undefined;
  return useMemo(() => {
    const tapper = new TapGestureRecognizer();
    tapper.onTap = () => tap.current();
    if (!hasLong) return [tapper];
    const presser = new LongPressGestureRecognizer();
    presser.onLongPress = (recognizer) => {
      if (recognizer.state === GestureRecognizerState.Began) long.current?.();
    };
    return [tapper, presser];
  }, [hasLong]);
}

/* ---------------------------------------------------------------------------------------
 * Text
 * ------------------------------------------------------------------------------------- */

export type LabelRole = TypeRole | "micro";

const WEIGHT: Record<400 | 500 | 600 | 700, FontWeight> = { 400: "regular", 500: "medium", 600: "semibold", 700: "bold" };

export interface LabelProps {
  readonly role?: LabelRole;
  readonly color: RGBA;
  readonly children: string;
  /** One line with an ellipsis (uses the fast Core Text path on iOS). */
  readonly oneLine?: boolean;
  /** Use the fixed-row type scale while allowing a second line. */
  readonly fixedRow?: boolean;
  readonly lines?: number;
  readonly align?: "start" | "center" | "end";
  readonly weight?: 400 | 500 | 600;
  readonly marginTop?: number;
}

/** Text in one of the type roles. Always sets a colour: the default would be black. */
export function Label({ role = "body", color, children, oneLine, fixedRow, lines, align, weight, marginTop }: LabelProps) {
  const token = MOBILE_TYPE_SCALE[role === "micro" ? "meta" : role];
  const fontSize = useTextSize(token.sizePx, oneLine === true || fixedRow === true || role === "micro");
  const common = {
    fontSize,
    lineHeight: Math.round(fontSize * token.lineHeight),
    fontWeight: WEIGHT[weight ?? token.weight],
    color: css(color),
    textAlign: align,
    layout: marginTop === undefined ? undefined : { marginTop },
  } as const;
  if (oneLine === true) {
    return (
      <Text {...common} numberOfLines={1} iosRenderer="core-text">
        {children}
      </Text>
    );
  }
  return (
    <Text {...common} numberOfLines={lines ?? 0}>
      {children}
    </Text>
  );
}

/** Nitro Text has no font feature switch. Keep punctuation narrow and every digit
 * in the same slot. Screen readers get one native utterance for the whole value. */
export const NumericLabel = memo(function NumericLabel({
  children, color, role = "meta", weight = 500, width,
}: Pick<LabelProps, "color" | "role" | "weight"> & { children: string | number; width?: number }) {
  const token = MOBILE_TYPE_SCALE[role === "micro" ? "meta" : role];
  const fontSize = useTextSize(token.sizePx, true);
  const value = String(children);
  const { screenReader } = useAccessibility();
  return <View layout={{ width, flexDirection: "row", justifyContent: "flex-end", alignItems: "center" }}>
    {screenReader ? <Label role={role} color={color} oneLine weight={weight}>{value}</Label> :
      Array.from(value, (char, index) => (
        <Text key={index} iosRenderer="core-text" numberOfLines={1} textAlign="center"
          layout={{ width: Math.ceil(fontSize * (/[0-9]/.test(char) ? 0.64 : /[.,: ]/.test(char) ? 0.32 : 1)) }}
          fontSize={fontSize} lineHeight={Math.round(fontSize * token.lineHeight)}
          color={css(color)} fontWeight={WEIGHT[weight]}>{char}</Text>
      ))}
  </View>;
});

export interface TapProps {
  readonly label?: string;
  readonly selected?: boolean;
  readonly disabled?: boolean;
  readonly onTap: () => void;
  readonly onLongPress?: () => void;
  readonly children: ReactNode;
  readonly layout?: ViewProps["layout"];
  readonly style?: ViewProps["style"];
  /** Optional subtle spring scale dip on tap (default false for list rows, true for buttons/pills). */
  readonly pulse?: boolean;
  readonly haptic?: HapticStyle;
}

/** A tappable container; give it at least 44pt in both directions. */
export function Tap({ label, selected = false, disabled = false, onTap, onLongPress, children, layout, style, pulse = false, haptic }: TapProps) {
  const ref = useRef<ViewRef>(null);
  const handleTap = () => {
    if (disabled) return;
    if (pulse && !label) pulseScale(ref.current, 0.96);
    if (haptic !== undefined) void triggerHaptic(haptic);
    onTap();
  };
  useLayoutEffect(() => {
    if (label) configureButton(ref.current, label, selected, disabled);
  }, [label, selected, disabled]);
  const gestures = useGestures(handleTap, onLongPress);
  return (
    <View ref={ref} layout={layout} style={style} gestureRecognizers={disabled ? undefined : gestures}>
      {children}
    </View>
  );
}

/* ---------------------------------------------------------------------------------------
 * Formatting helpers
 * ------------------------------------------------------------------------------------- */

export function formatDuration(ms: number | undefined): string {
  if (ms === undefined || !Number.isFinite(ms) || ms < 0) return "";
  const total = Math.round(ms / 1000);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const two = (n: number) => (n < 10 ? `0${n}` : String(n));
  return h > 0 ? `${h}:${two(m)}:${two(s)}` : `${m}:${two(s)}`;
}

/** Locale tag for `Intl` dates: the device's own region format while it matches the UI language. */
export function dateLocale(): string | undefined {
  const active = getActiveLocale();
  return resolveSystemLocale() === active ? undefined : active;
}

/** Local date and system clock time from epoch milliseconds (or seconds); empty when unknown. */
export function formatDate(epoch: number | undefined): string {
  if (epoch === undefined || !Number.isFinite(epoch) || epoch <= 0) return "";
  const date = new Date(epoch < 1e11 ? epoch * 1000 : epoch);
  return date.toLocaleDateString(dateLocale(),{year:"numeric",month:"short",day:"numeric"})+" · "+clockTime(date.getTime());
}

export function formatAgo(epoch: number): string {
  if (!epoch) return tr("time.never");
  const seconds = Math.max(0, Math.round((Date.now() - epoch) / 1000));
  if (seconds < 45) return tr("time.just_now");
  if (seconds < 3600) return tr("time.minutes_ago", { count: Math.round(seconds / 60) });
  if (seconds < 86400) return tr("time.hours_ago", { count: Math.round(seconds / 3600) });
  return tr("time.days_ago", { count: Math.round(seconds / 86400) });
}

/** Natural aspect (width / height) clamped to 0.55..1.8; 1 when unknown. */
export function naturalAspect(item: PhoenixItem): number {
  return item.width > 0 && item.height > 0 ? Math.min(1.8, Math.max(0.55, item.width / item.height)) : 1;
}

/* ---------------------------------------------------------------------------------------
 * Pills, chips, buttons, glass
 * ------------------------------------------------------------------------------------- */

export type Tone = "neutral" | "accent" | "success" | "warn" | "danger";

function toneColors(palette: SuzakuPalette, tone: Tone): { fg: RGBA; bg: RGBA } {
  switch (tone) {
    case "accent":
      return { fg: palette.accent, bg: withAlpha(palette.accent, 0.16) };
    case "success":
      return { fg: palette.online, bg: withAlpha(palette.online, 0.16) };
    case "warn":
      return { fg: palette.warn, bg: withAlpha(palette.warn, 0.16) };
    case "danger":
      return { fg: palette.heart, bg: withAlpha(palette.heart, 0.16) };
    case "neutral":
      return { fg: palette.text2, bg: palette.ctlStrong };
  }
}

function PillBody({ label, tone, role }: { readonly label: string; readonly tone: Tone; readonly role: "meta" | "micro" }) {
  const { palette } = useTheme();
  const colors = toneColors(palette, tone);
  return (
    <View
      layout={{ paddingHorizontal: 9, minHeight: role === "micro" ? 20 : 24, justifyContent: "center", alignSelf: "flex-start" }}
      style={{ cornerRadius: 12, background: css(colors.bg) }}
    >
      <Label role={role} oneLine color={colors.fg}>
        {label}
      </Label>
    </View>
  );
}

export interface PillProps {
  readonly label: string;
  readonly tone?: Tone;
  readonly small?: boolean;
  readonly onTap?: () => void;
}

/** A small read-only status badge (tappable when `onTap` is set). */
export function Pill({ label, tone = "neutral", small = false, onTap }: PillProps) {
  const body = <PillBody label={label} tone={tone} role={small ? "micro" : "meta"} />;
  return onTap === undefined ? body : <Tap onTap={onTap}>{body}</Tap>;
}

export interface GlassButtonProps {
  readonly label: string;
  readonly onTap: () => void;
  readonly primary?: boolean;
  readonly danger?: boolean;
  readonly disabled?: boolean;
  readonly flex?: number;
  /** Compact (36pt) instead of the 48pt default. */
  readonly compact?: boolean;
}

/** Action button; `primary` uses a solid accent fill so white text stays crisp in Light & Dark Mode. */
export function GlassButton({ label, onTap, primary = false, danger = false, disabled = false, flex, compact = false }: GlassButtonProps) {
  const { palette } = useTheme();
  const ref = useRef<ViewRef>(null);
  const handleTap = () => {
    if (disabled) return;
    void triggerHaptic("light");
    onTap();
  };
  useLayoutEffect(() => configureButton(ref.current, label, false, disabled), [label, disabled]);
  const gestures = useGestures(disabled ? () => undefined : handleTap);
  const fill = danger ? themeFor("light").palette.danger : palette.accentFill;
  const filled = primary || danger;
  const radius = compact ? 16 : 24;
  return (
    <View ref={ref} layout={{ flex, flexShrink: flex === undefined ? 0 : 1 }}>
      {filled ? (
        <View
          style={{
            cornerRadius: radius,
            background: css(disabled ? palette.ctl : fill),
          }}
          layout={{
            minHeight: compact ? 44 : 48,
            paddingHorizontal: compact ? 14 : 20,
            justifyContent: "center",
            alignItems: "center",
          }}
          gestureRecognizers={gestures}
        >
          <Label role={compact ? "meta" : "body"} weight={600} oneLine align="center" color={disabled ? palette.text2 : palette.onAccent}>
            {label}
          </Label>
        </View>
      ) : (
        <View
          style={{
            cornerRadius: radius,
            opacity: disabled ? 0.72 : 1,
            background: css(palette.chip),
          }}
          layout={{
            minHeight: compact ? 44 : 48,
            paddingHorizontal: compact ? 14 : 20,
            justifyContent: "center",
            alignItems: "center",
          }}
          gestureRecognizers={gestures}
        >
          <Label role={compact ? "meta" : "body"} weight={600} oneLine align="center" color={palette.text}>
            {label}
          </Label>
        </View>
      )}
    </View>
  );
}

export interface LiquidGlassBarProps {
  readonly children: ReactNode;
  readonly layout?: ViewProps["layout"];
  readonly cornerRadius?: number;
}

/** Floating chrome: Liquid Glass where supported, a crisp frosted fallback on iOS 18 / Android. */
export function LiquidGlassBar({ children, layout, cornerRadius = 24 }: LiquidGlassBarProps) {
  const { mode, glass, palette } = useTheme();
  const { reduceTransparency } = useAccessibility();
  if (!isLiquidGlassSupported || reduceTransparency) {
    return <View layout={{ borderWidth: 1, ...layout }}
      style={{ cornerRadius, background: css(reduceTransparency ? palette.panel : glass.fill), borderColor: css(glass.border) }}>
      {children}
    </View>;
  }
  return <LiquidGlassView animated={false} colorScheme={mode} style={{ cornerRadius }} layout={layout}>{children}</LiquidGlassView>;
}

/** A horizontally scrolling row (chips, segmented controls). */
export function HScroll({ children, paddingHorizontal = 16 }: { readonly children: ReactNode; readonly paddingHorizontal?: number }) {
  return (
    <ScrollView layout={{ flex: 0, flexDirection: "row", flexShrink: 0 }} showsHorizontalScrollIndicator={false}>
      <ScrollViewContent layout={{ flexShrink: 0, flexDirection: "row", alignItems: "center", paddingHorizontal }}>
        {children}
      </ScrollViewContent>
    </ScrollView>
  );
}

export function ProgressBar({ value }: { readonly value: number }) {
  const { palette } = useTheme();
  const clamped = Math.min(1, Math.max(0, Number.isFinite(value) ? value : 0));
  return (
    <View layout={{ height: 6, flexDirection: "row", overflow: "hidden" }} style={{ cornerRadius: 3, background: css(palette.ctlStrong) }}>
      <View layout={{ flex: clamped }} style={{ background: css(palette.text2) }} />
      <View layout={{ flex: 1 - clamped }} />
    </View>
  );
}

/* ---------------------------------------------------------------------------------------
 * Liquid Glass kit (suzaku-mobile-v3): droplets, pills, sheet cards, capsule rows
 * ------------------------------------------------------------------------------------- */

/**
 * Emoji-capable symbols forced to text presentation (U+FE0E), so iOS never swaps them for a
 * colourful emoji glyph. Written as escapes: the UI source contains no bare ▶ ↗ ♥.
 */
export const GLYPH = { play: "\u25B6\uFE0E", share: "\u2197\uFE0E", heart: "\u2665\uFE0E" } as const;
/** Opaque-ish glass stand-in where Liquid Glass is unavailable. */
export const darkFallback = css(DARKROOM.controls);

/**
 * Real iOS 26 glass lenses sit together in one `LiquidGlassContainerView` so neighbouring
 * droplets merge and refract as a group. Elsewhere it renders as a plain row/view.
 */
export function GlassCluster({ children, layout, spacing = 10 }: { readonly children: ReactNode; readonly layout?: ViewProps["layout"]; readonly spacing?: number }) {
  return (
    <LiquidGlassContainerView spacing={spacing} layout={layout}>
      {children}
    </LiquidGlassContainerView>
  );
}

export function glassStyle(theme: SuzakuTheme, dark: boolean, cornerRadius: number, fill?: RGBA) {
  if (fill !== undefined) return { cornerRadius, background: css(fill) };
  if (isLiquidGlassSupported) return { cornerRadius };
  return { cornerRadius, background: dark ? darkFallback : css(theme.glass.fill), borderColor: css(theme.glass.border) };
}

/** Floating Liquid Glass card for menus, popovers, and toasts, with a crisp solid/frosted fallback. */
export function GlassSheetCard({
  children,
  layout,
  dark = false,
  radius = 20,
  variant = "sheet",
  solid = false,
}: {
  readonly children: ReactNode;
  readonly layout?: ViewProps["layout"];
  readonly dark?: boolean;
  readonly radius?: number;
  readonly variant?: GlassVariant;
  /** Force opaque solid fallback (e.g. when hosted inside another LiquidGlassView). */
  readonly solid?: boolean;
}) {
  const { mode, palette, glass } = useTheme();
  const { reduceTransparency } = useAccessibility();
  const solidContext = useContext(SolidControls);
  const material = resolveGlassMaterial({
    variant,
    dark,
    mode,
    supported: isLiquidGlassSupported,
    reduceTransparency,
    solid: solid || solidContext,
    palettePanel: palette.panel,
    glassFill: glass.fill,
  });
  if (!material.useNativeGlass) {
    return (
      <View
        layout={{ borderWidth: 1, ...layout, overflow: "hidden" }}
        style={{
          cornerRadius: radius,
          cornerCurve: "continuous",
          background: material.fallbackBackground,
          borderColor: material.fallbackBorderColor,
          boxShadow: [{ offsetX: 0, offsetY: 4, blurRadius: 16, color: material.fallbackShadowColor }],
        }}
      >
        {children}
      </View>
    );
  }
  return (
    <LiquidGlassView
      animated={false}
      effect={material.effect}
      colorScheme={material.colorScheme}
      tintColor={material.tintColor}
      layout={{ ...layout, overflow: "hidden" }}
      style={{ cornerRadius: radius, cornerCurve: "continuous" }}
    >
      {children}
    </LiquidGlassView>
  );
}

/** A view's frame in window coordinates, in points. */
export interface WindowFrame { readonly x: number; readonly y: number; readonly width: number; readonly height: number }

export function FolderIcon({ color, size = 18 }: { readonly color: RGBA; readonly size?: number }) {
  return <SvgIcon name="folder" color={color} size={size} />;
}

/** Round status dot. */
export function Dot({ color, size = 8 }: { readonly color: RGBA; readonly size?: number }) {
  return <View layout={{ width: size, height: size, flexShrink: 0 }} style={{ cornerRadius: size / 2, background: css(color) }} />;
}

/** Spring-animated switch drawn from native views; 44pt-tall tap area + selection haptic. */
export function Toggle({ label, value, onChange }: { readonly label: string; readonly value: boolean; readonly onChange: (value: boolean) => void }) {
  const { palette } = useTheme();
  const t = useT();
  const spoken = label + ", " + t(value ? "chrome.toggle_on" : "chrome.toggle_off");
  const button = useRef<ViewRef>(null);
  useLayoutEffect(() => configureButton(button.current, spoken, value), [spoken, value]);
  const thumbRef = useRef<ViewRef>(null);
  const initialized = useRef(false);
  useLayoutEffect(() => {
    const view = thumbRef.current;
    if (view === null) return;
    const tx = value ? 18 : 0;
    if (!initialized.current) {
      initialized.current = true;
      view.setTranslation(tx, 0, 0);
      return;
    }
    runSpring(view, "snap", () => {
      view.setTranslation(tx, 0, 0);
    });
  }, [value]);
  const gestures = useGestures(() => {
    void triggerHaptic("selection");
    onChange(!value);
  });
  return (
    <View ref={button} layout={{ width: 56, height: 44, justifyContent: "center", alignItems: "flex-end", flexShrink: 0 }} gestureRecognizers={gestures}>
      <View
        layout={{ width: 46, height: 28, padding: 2, flexDirection: "row", alignItems: "center" }}
        style={{ cornerRadius: 14, background: css(value ? palette.accentFill : palette.ctlStrong) }}
      >
        <View
          ref={thumbRef}
          layout={{ width: 24, height: 24 }}
          style={{ cornerRadius: 12, background: "rgb(255, 255, 255)", boxShadow: [{ offsetX: 0, offsetY: 1, blurRadius: 3, color: "rgba(0, 0, 0, 0.18)" }] }}
        />
      </View>
    </View>
  );
}

/* ---------------------------------------------------------------------------------------
 * Colour swatches + palette strip
 * ------------------------------------------------------------------------------------- */

const COLOR_NAME_KEYS: Readonly<Record<ColorFamily, TranslationKey>> = {
  red: "colorname.red",
  orange: "colorname.orange",
  yellow: "colorname.yellow",
  green: "colorname.green",
  cyan: "colorname.cyan",
  blue: "colorname.blue",
  purple: "colorname.purple",
  pink: "colorname.pink",
  neutral: "colorname.mono",
};

/** Colour families in picker order. Read their names with `colorFamilyLabel` or `label`, both in the UI language. */
export const COLOR_FAMILIES: readonly { readonly id: ColorFamily; readonly label: string; readonly rgb: string }[] = ([
  { id: "red", rgb: "#ef4444" },
  { id: "orange", rgb: "#f97316" },
  { id: "yellow", rgb: "#eab308" },
  { id: "green", rgb: "#22c55e" },
  { id: "cyan", rgb: "#06b6d4" },
  { id: "blue", rgb: "#3b82f6" },
  { id: "purple", rgb: "#a855f7" },
  { id: "pink", rgb: "#ec4899" },
  { id: "neutral", rgb: "#9ca3af" },
] as const).map((entry) => ({
  ...entry,
  get label() {
    return colorFamilyLabel(entry.id);
  },
}));

export function colorFamilyLabel(family: ColorFamily): string {
  return tr(COLOR_NAME_KEYS[family]);
}

const swatchCss = (swatch: PaletteSwatch | undefined, fallback: string): string =>
  swatch === undefined ? fallback : `rgb(${swatch.color[0]}, ${swatch.color[1]}, ${swatch.color[2]})`;

/** Shared dark stage for the viewer and the edit preview. */
export function viewerStage(_item: PhoenixItem) {
  return css(DARKROOM.canvas);
}

/** Gradient background built from an item's colour palette (also the placeholder while a photo loads). */
export function paletteBackground(item: PhoenixItem, fallback: string) {
  const [a, b, c] = item.palettes;
  return {
    type: "linear-gradient" as const,
    colors: [swatchCss(a, fallback), swatchCss(b ?? a, fallback), swatchCss(c ?? b ?? a, fallback)],
    start: { x: 0, y: 0 },
    end: { x: 1, y: 1 },
  };
}

/* ---------------------------------------------------------------------------------------
 * Thumbnails
 * ------------------------------------------------------------------------------------- */

const FILL = { position: "absolute", top: 0, left: 0, right: 0, bottom: 0 } as const;

export interface MediaImageProps {
  readonly item: PhoenixItem;
  readonly contain?: boolean;
  /** Layer the full-resolution original over the instant thumbnail. */
  readonly useOriginal?: boolean;
  readonly fullResolution?: boolean;
  /** Pause animated image playback by displaying the static preview frame. */
  readonly paused?: boolean;
  /** Monotonic key to restart animated image playback from frame 1. */
  readonly replayKey?: number;
}

function isVectorExtension(ext: string): boolean {
  const normalized = ext.trim().replace(/^\./, "").toLowerCase();
  return normalized === "svg" || normalized === "svgz";
}

/**
 * The picture itself, absolutely filling its parent. The thumbnail paints at once; with
 * `useOriginal` the current original replaces it as soon as the requested size is ready.
 */
export function MediaImage({ item, contain = false, useOriginal = false, fullResolution = true, paused = false, replayKey = 0 }: MediaImageProps) {
  const client = useMediaClient();
  const cacheThumb = client === "sample" ? true : !(client?.isProtectedItem?.(item) ?? false);
  const thumbVersion = client === "sample" ? 0 : (client?.thumbnailVersion?.(item.id) ?? 0);
  const thumbRevision = item.modifiedAt && item.modifiedAt > 0 ? Math.trunc(item.modifiedAt) : 0;
  const effectiveRevision = thumbRevision > 0 || thumbVersion > 0 ? thumbRevision + thumbVersion : 0;
  const thumb = useMemo(
    () => client === "sample" ? demoImageFor(item.id) : client?.thumbnailLoader(item.id, cacheThumb, effectiveRevision || undefined),
    [client, item.id, cacheThumb, effectiveRevision],
  );
  // Raw `.svg` / `.svgz`, `.psd`, and camera RAW originals cannot be decoded reliably by native
  // iOS/Android bitmap decoders (and can be hundreds of megabytes); keep the daemon's rasterized
  // thumbnail preview instead.
  const wantsOriginal = useOriginal && !paused && !isVectorExtension(item.ext) && !isPsdExtension(item.ext) && !isRawExtension(item.ext) && (item.kind === "image" || item.kind === "animated_image");
  const original = useMemo(() => wantsOriginal && client !== "sample" ? client?.originalLoader(item.id) : undefined,
    [client, item.id, wantsOriginal, thumbRevision]);
  const mode = contain ? "contain" : "cover";
  const thumbKey =
    thumbVersion > 0
      ? `${item.id}:${thumbRevision}:v${thumbVersion}`
      : thumbRevision > 0
        ? `${item.id}:${thumbRevision}`
        : item.id;
  const images = (
    <>
      {thumb === undefined ? null : <Image key={thumbVersion > 0 ? thumbKey : undefined} image={thumb} recyclingKey={thumbKey} resizeMode={mode} layout={FILL} />}
      {original === undefined ? null : (
        <Image key={replayKey > 0 ? `${item.id}:orig:${replayKey}` : undefined} image={original} recyclingKey={`${item.id}:original:${thumbRevision}:${replayKey}`} decodeSize={fullResolution ? "original" : "view"} resizeMode={mode} layout={FILL} />
      )}
    </>
  );
  const edit=item.imageEdit;
  return edit && (edit.turns || edit.flip_h || edit.crop) && item.width && item.height
    ? <EditedFrame edit={edit} width={item.width} height={item.height} contain={contain}>{images}</EditedFrame>
    : images;
}

function Badge({ children, tone }: { readonly children: string; readonly tone?: RGBA }) {
  const { palette } = useTheme();
  return (
    <View
      layout={{ paddingHorizontal: 6, paddingVertical: 2, borderWidth: 0.5 }}
      style={{ cornerRadius: 7, cornerCurve: "continuous", background: css(DARKROOM.badge), borderColor: "rgba(255, 255, 255, 0.14)" }}
    >
      <Label role="micro" oneLine color={tone ?? palette.onScrim}>
        {children}
      </Label>
    </View>
  );
}

function FormatCard({ item, compact = false }: { readonly item: PhoenixItem; readonly compact?: boolean }) {
  const { palette } = useTheme();
  const t = useT();
  const ext = item.ext === "" ? t("chrome.badge_file") : item.ext.toUpperCase().slice(0, 5);
  return (
    <View layout={{ ...FILL, justifyContent: "center", alignItems: "center", padding: compact ? 4 : 6 }} style={{ background: css(palette.ctlStrong) }}>
      <View layout={{ paddingHorizontal: compact ? 7 : 10, paddingVertical: compact ? 3 : 6 }} style={{ cornerRadius: compact ? 6 : 8, background: css(palette.ctl) }}>
        <Label role={compact ? "meta" : "title"} weight={600} oneLine align="center" color={palette.text2}>
          {ext}
        </Label>
      </View>
      {compact ? null : (
        <Label role="micro" oneLine align="center" color={palette.text3} marginTop={6}>
          {formatBytes(item.size)}
        </Label>
      )}
    </View>
  );
}

export interface ThumbProps {
  readonly item: PhoenixItem;
  /** Width / height of the frame; defaults to the item's natural aspect clamped to 0.55..1.8. */
  readonly aspect?: number;
  readonly contain?: boolean;
  readonly cornerRadius?: number;
  /** Overlay the rating and favourite marks (grid cells). */
  readonly marks?: boolean;
  /** Layer the full-resolution original over the thumbnail. */
  readonly useOriginal?: boolean;
  readonly fullResolution?: boolean;
  /** Show the selection ring (multi-select mode). */
  readonly selecting?: boolean;
  readonly selected?: boolean;
  /** Explicit pixel height. When set the frame is `100% × height` and `aspect` is ignored. */
  readonly height?: number;
  /** Show format (RAW / PDF / GIF) and duration badges. Default true. */
  readonly badges?: boolean;
  /** Pause animated image playback by pinning the static preview frame. */
  readonly paused?: boolean;
  /** Restart animated image playback when incremented. */
  readonly replayKey?: number;
}

/** Short format badge text for raw files, documents and GIFs; empty for ordinary photos. */
export function formatBadge(item: PhoenixItem): string {
  const ext = item.ext.toLowerCase();
  if (item.kind === "animated_image") return "GIF";
  if (isRawExtension(ext) || ext === "raw") return ext === "raf" || ext === "dng" ? ext.toUpperCase() : "RAW";
  if (item.kind === "other") return ext === "" ? tr("chrome.badge_file") : ext.toUpperCase().slice(0, 5);
  return "";
}

/**
 * One media cell: palette gradient placeholder, instant thumbnail, optional original, format
 * and duration badges, rating/heart marks and the multi-select checkmark.
 */
export function Thumb({
  item, aspect, contain = false, cornerRadius = 10, marks = false, useOriginal = false, fullResolution, selecting = false, selected = false, height, badges = true, paused = false, replayKey = 0,
}: ThumbProps) {
  const { mode, palette } = useTheme();
  const t = useT();
  const ratio = aspect ?? naturalAspect(item);
  const favourite = isFavourite(item);
  const duration = item.kind === "video" ? formatDuration(item.durationMs) : "";
  const isFile = item.kind === "other";
  // Pure 1px optical image ring (white 10% dark / black 10% light — never tinted gray).
  const opticalRing = mode === "dark" ? "rgba(255, 255, 255, 0.10)" : "rgba(0, 0, 0, 0.10)";
  return (
    <View
      layout={height === undefined
        ? { aspectRatio: ratio, overflow: "hidden", borderWidth: 0 }
        : { width: "100%", height, overflow: "hidden", borderWidth: 0 }}
      style={{
        cornerRadius,
        cornerCurve: "continuous",
        borderColor: selected ? css(palette.accent) : (contain ? "transparent" : opticalRing),
        background: isFile ? css(palette.panel) : contain ? "transparent" : paletteBackground(item, css(palette.cell)),
      }}
    >
      {isFile ? <FormatCard item={item} compact={height !== undefined && height <= 76} /> : <MediaImage item={item} contain={contain} useOriginal={useOriginal} fullResolution={fullResolution} paused={paused} replayKey={replayKey} />}
      {badges && formatBadge(item) !== "" && !isFile ? (
        <View layout={{ position: "absolute", left: 5, top: 5 }}>
          <Badge>{formatBadge(item)}</Badge>
        </View>
      ) : null}
      {badges && item.kind === "video" ? (
        <View layout={{ position: "absolute", right: 5, bottom: 5 }}>
          <Badge>{duration === "" ? `${GLYPH.play} ${t("chrome.badge_video")}` : `${GLYPH.play} ${duration}`}</Badge>
        </View>
      ) : null}
      {badges && marks && (item.star >= 4 || favourite) ? (
        <View
          layout={{ position: "absolute", left: 5, bottom: 5, flexDirection: "row", alignItems: "center", paddingHorizontal: 6, paddingVertical: 2, borderWidth: 0.5 }}
          style={{ cornerRadius: 7, cornerCurve: "continuous", background: css(DARKROOM.badge), borderColor: "rgba(255, 255, 255, 0.14)" }}
        >
          {favourite ? (
            <Label role="micro" oneLine color={darkroomPalette.heart}>
              {GLYPH.heart}
            </Label>
          ) : null}
          {favourite && item.star >= 4 ? <View layout={{ width: 4 }} /> : null}
          {item.star >= 4 ? (
            <Label role="micro" oneLine color={darkroomPalette.star}>
              {`★${item.star}`}
            </Label>
          ) : null}
        </View>
      ) : null}
      {selected ? <View layout={FILL} style={{ background: "rgba(0,0,0,0.18)" }} /> : null}
      {selecting ? (
        <View
          layout={{ position: "absolute", right: 6, top: 6, width: 24, height: 24, justifyContent: "center", alignItems: "center", borderWidth: 2 }}
          style={{
            cornerRadius: 12,
            borderColor: "rgba(255, 255, 255, 0.95)",
            background: selected ? css(palette.accentFill) : "transparent",
            boxShadow: [{ offsetX:0, offsetY:1, blurRadius:3, color:"rgba(0,0,0,0.7)" }],
          }}
        >
          {selected ? (
            <SvgIcon name="check" color={palette.onAccent} size={14} />
          ) : (
            <View />
          )}
        </View>
      ) : null}
    </View>
  );
}

/* ---------------------------------------------------------------------------------------
 * Stars
 * ------------------------------------------------------------------------------------- */

/* ---------------------------------------------------------------------------------------
 * Status
 * ------------------------------------------------------------------------------------- */

export interface ConnectionSummary {
  readonly tone: Tone;
  readonly short: string;
  readonly detail: string;
  readonly actionable: boolean;
}

/** One place that turns store state into the words and colours every status badge uses. */
export function useConnectionSummary(): ConnectionSummary {
  const { connectionStatus, connectionMessage, connectionMessageKey, pendingQueue, pairingNotSaved, demoMode } = usePhoenixCore();
  const t = useT();
  const failed = pendingQueue.filter(entry => entry.error).length;
  const queued = pendingQueue.length;
  const offlineQueue = t("sync.offline") + " · " + t("count.queued", { count: queued });
  switch (connectionStatus) {
    case "demo":
      return { tone: "accent", short: t("chrome.demo"), detail: t("chrome.demo_library_detail"), actionable: false };
    case "connecting":
      return { tone: "neutral", short: t("sync.connecting"), detail: t("chrome.connecting_to_desktop"), actionable: false };
    case "connected":
      if (pairingNotSaved) return {
        tone: "warn", short: t("chrome.pairing_not_saved"), actionable: true,
        detail: t("chrome.pairing_not_saved_detail"),
      };
      if (failed) return {
        tone: "danger", short: t("count.failed", { count: failed }), actionable: true,
        detail: t("chrome.changes_need_review", { count: failed }),
      };
      return queued > 0
        ? { tone: "neutral", short: t("count.queued", { count: queued }), detail: t("chrome.syncing_changes", { count: queued }), actionable: true }
        : { tone: "success", short: t("chrome.live"), detail: t("chrome.connected_to_desktop"), actionable: false };
    case "offline":
      return {
        tone: "warn",
        short: queued > 0 ? offlineQueue : t("sync.offline"),
        detail: connectionMessageKey === "error.upload_interrupted" ? connectionMessage :
          queued > 0 ? offlineQueue : t("chrome.offline_browsing_cached"),
        actionable: true,
      };
    case "error":
      if (/busy|try again later|503|429/i.test(connectionMessage)) return {
        tone:"neutral",short:t("chrome.desktop_busy"),detail:t("chrome.desktop_busy_retrying"),actionable:false,
      };
      return {
        tone: "danger",
        short: t("chrome.error"),
        detail: connectionMessage === "" ? (demoMode ? t("chrome.something_went_wrong") : t("chrome.could_not_reach_desktop")) : connectionMessage,
        actionable: true,
      };
  }
}

export interface StatusBannerProps {
  /** Always show (Server screen); otherwise the banner hides while everything is fine. */
  readonly always?: boolean;
}

/** Offline / syncing / error strip. Tapping it retries the connection or flushes the queue. */
/** Height the banner takes (fixed 52pt plus its 8pt top margin) so a List header can carry an explicit height. */
export const STATUS_BANNER_HEIGHT = 60;

// The active desktop row already carries connection state. A reconnect or a
// fast "seen" acknowledgement must never insert a row under a user's finger.
function useBanner(always: boolean) {
  const store = usePhoenixCore();
  const summary = useConnectionSummary();
  const visible = always || store.connectionStatus === "offline" || store.connectionStatus === "error"
    || (store.connectionStatus === "connecting" && !store.hasDesktop)
    || (store.connectionStatus === "connected" && (summary.tone === "danger" || store.pairingNotSaved));
  return { summary, visible, store };
}

export function useStatusBannerHeight(always = false): number {
  return useBanner(always).visible ? STATUS_BANNER_HEIGHT : 0;
}

export function StatusBanner({ always = false }: StatusBannerProps) {
  const { mode, palette } = useTheme();
  const { reduceTransparency } = useAccessibility();
  const { summary, visible, store } = useBanner(always);
  const { openWorkspaceLibrary } = useChromePrefs();
  const t = useT();
  if (!visible) return null;
  const setup = store.needsAccessCode || !store.hasDesktop;
  const failed = store.connectionStatus === "connected" && summary.tone === "danger";
  const retrySave = store.pairingNotSaved && store.connectionStatus === "connected";
  const action = setup ? t("chrome.pair_desktop") : failed ? t("chrome.review") : retrySave ? t("common.save") : store.connectionStatus === "connected" ? t("chrome.sync") : t("common.retry");
  const act = () => {
    if (setup || failed) openWorkspaceLibrary();
    else if (retrySave) void store.rememberDesktop();
    else if (store.connectionStatus === "connected") void store.flushQueue();
    else void store.connect();
  };
  const colors = toneColors(palette, summary.tone);
  const useGlass = isLiquidGlassSupported && !reduceTransparency;
  const layout: ViewProps["layout"] = {
    flexDirection: "row",
    alignItems: "center",
    marginHorizontal: 16,
    marginTop: 8,
    paddingHorizontal: 16,
    paddingVertical: 10,
    minHeight: STATUS_BANNER_HEIGHT - 8,
    gap: 10,
  };
  const body = <>
    <View layout={{ width: 8, height: 8, flexShrink: 0 }} style={{ cornerRadius: 4, background: css(colors.fg) }} />
    <View layout={{ flex: 1 }}>
      <Label role="meta" lines={2} color={colors.fg}>{summary.detail}</Label>
    </View>
    {summary.actionable && (
      <View layout={{ flexShrink: 0, paddingLeft: 4 }}>
        <Label role="meta" weight={600} oneLine color={colors.fg}>{action}</Label>
      </View>
    )}
  </>;
  if (useGlass) {
    const inner = (
      <LiquidGlassView
        animated={false}
        interactive={summary.actionable}
        effect="regular"
        colorScheme={mode}
        tintColor={css(withAlpha(colors.fg, 0.16))}
        layout={layout}
        style={{ cornerRadius: 20 }}
      >
        {body}
      </LiquidGlassView>
    );
    return summary.actionable
      ? <Tap label={action + ", " + summary.detail} onTap={act}>{inner}</Tap>
      : inner;
  }
  const style = { cornerRadius: 20, background: css(colors.bg) };
  return summary.actionable
    ? <Tap label={action + ", " + summary.detail} layout={layout} style={style} onTap={act}>{body}</Tap>
    : <View layout={layout} style={style}>{body}</View>;
}

export function EmptyState({ title, detail, action }: { readonly title: string; readonly detail: string; readonly action?: ReactNode }) {
  const { palette } = useTheme();
  return (
    <View layout={{ flex: 1, justifyContent: "center", alignItems: "center", padding: 32 }}>
      <Label role="title" align="center" color={palette.text}>
        {title}
      </Label>
      <Label role="body" align="center" color={palette.text2} marginTop={8}>
        {detail}
      </Label>
      {action === undefined ? null : <View layout={{ marginTop: 16 }}>{action}</View>}
    </View>
  );
}

/* ---------------------------------------------------------------------------------------
 * Toast + import + jumps
 * ------------------------------------------------------------------------------------- */

export interface ToastOptions {
  /** Override darkroom toast styling; when omitted, follows the enclosing AppFrame tone. */
  readonly dark?: boolean;
  /** Force opaque solid fallback (prevents glass-inside-glass when rendered inside a glass panel). */
  readonly solid?: boolean;
}

function ToastOverlay({
  show,
  text,
  bottom,
  dark,
  solid,
}: {
  readonly show: boolean;
  readonly text: string;
  readonly bottom: number;
  readonly dark?: boolean;
  readonly solid?: boolean;
}) {
  const { palette } = useTheme();
  const frameTone = useFrameTone();
  const isDark = dark ?? frameTone === "dark";
  const activePalette = isDark ? darkroomPalette : palette;
  return (
    <AnimatedPresence
      show={show}
      from="up"
      preset="move"
      exitMs={150}
      layout={{ position: "absolute", left: 16, right: 16, bottom, alignItems: "center" }}
      isUserInteractionEnabled={false}
    >
      <GlassSheetCard
        dark={isDark}
        solid={solid}
        radius={20}
        variant="sheet"
        layout={{ paddingHorizontal: 16, paddingVertical: 10, maxWidth: "100%" }}
      >
        <Label role="meta" lines={2} align="center" color={activePalette.text}>
          {text}
        </Label>
      </GlassSheetCard>
    </AnimatedPresence>
  );
}

function UndoToastOverlay({
  show,
  text,
  bottom,
  dark,
  solid,
  onUndo,
}: {
  readonly show: boolean;
  readonly text: string;
  readonly bottom: number;
  readonly dark?: boolean;
  readonly solid?: boolean;
  readonly onUndo: () => void;
}) {
  const { palette } = useTheme();
  const t = useT();
  const frameTone = useFrameTone();
  const isDark = dark ?? frameTone === "dark";
  const activePalette = isDark ? darkroomPalette : palette;
  return (
    <AnimatedPresence
      show={show}
      from="up"
      preset="move"
      exitMs={150}
      layout={{ position: "absolute", left: 16, right: 16, bottom, alignItems: "center" }}
    >
      <GlassSheetCard
        dark={isDark}
        solid={solid}
        radius={22}
        variant="sheet"
        layout={{ paddingLeft: 16, paddingRight: 4, height: 52, maxWidth: "100%", flexDirection: "row", alignItems: "center" }}
      >
        <View layout={{ flexShrink: 1, marginRight: 8 }}>
          <Label role="meta" oneLine color={activePalette.text}>
            {text}
          </Label>
        </View>
        <Tap
          pulse
          haptic="light"
          onTap={onUndo}
          layout={{ height: 44, paddingHorizontal: 16, justifyContent: "center" }}
          style={{ cornerRadius: 22, background: css(activePalette.accentSoft) }}
        >
          <Label role="meta" weight={600} oneLine color={activePalette.accent}>
            {t("common.undo")}
          </Label>
        </Tap>
      </GlassSheetCard>
    </AnimatedPresence>
  );
}

/** Floating one-line confirmation with smooth spring slide-in and fade-out. Render `toast` last inside a `flex: 1` root. */
export function useToast(options?: ToastOptions): { readonly toast: ReactNode; readonly show: (text: string) => void } {
  const [text, setText] = useState("");
  const lastText = useRef("");
  if (text !== "") lastText.current = text;
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const insets = useSafeAreaInsets();
  useEffect(() => () => { if (timer.current !== null) clearTimeout(timer.current); }, []);
  const show = useCallback((next: string) => {
    setText(next);
    if (timer.current !== null) clearTimeout(timer.current);
    timer.current = setTimeout(() => setText(""), 2600);
  }, []);
  const toast = (
    <ToastOverlay
      show={text !== ""}
      text={text || lastText.current}
      bottom={insets.bottom + 84}
      dark={options?.dark}
      solid={options?.solid}
    />
  );
  return { toast, show };
}

/**
 * A toast with an Undo button (Trash from the viewer or the selection bar). Unlike `useToast` it
 * takes taps; it stays 5 seconds so there is time to reach the button.
 */
export function useUndoToast(
  bottomOffset = 84,
  isCurrent?: () => boolean,
  options?: ToastOptions,
): { readonly toast: ReactNode; readonly show: (text: string, onUndo: () => void) => void } {
  const [entry, setEntry] = useState<{ readonly text: string; readonly onUndo: () => void } | null>(null);
  const lastText = useRef("");
  if (entry !== null) lastText.current = entry.text;
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const insets = useSafeAreaInsets();
  useLayoutEffect(() => {
    setEntry(null);
    return () => { if (timer.current !== null) clearTimeout(timer.current); };
  }, [isCurrent]);
  const show = useCallback((text: string, onUndo: () => void) => {
    if (isCurrent && !isCurrent()) return;
    // A native tap can arrive after a profile switch but before the next layout.
    setEntry({ text, onUndo: () => { if (!isCurrent || isCurrent()) onUndo(); } });
    if (timer.current !== null) clearTimeout(timer.current);
    timer.current = setTimeout(() => setEntry(null), 5000);
  }, [isCurrent]);
  const toast = (
    <UndoToastOverlay
      show={entry !== null}
      text={entry?.text ?? lastText.current}
      bottom={insets.bottom + bottomOffset}
      dark={options?.dark}
      solid={options?.solid}
      onUndo={() => {
        if (entry === null) return;
        if (timer.current !== null) clearTimeout(timer.current);
        setEntry(null);
        entry.onUndo();
      }}
    />
  );
  return { toast, show };
}

/** Phone import (D39): pick a photo/video or file and upload it, queueing while offline. */
export function useImporter(onResult?: (message: string) => void, folderId?: string) {
  const { openWorkspaceLibrary } = useChromePrefs();
  const store = usePhoenixCore();
  const [busy, setBusy] = useState(false);
  const [error,setError] = useState("");
  const notify = useRef(onResult);
  notify.current = onResult;
  const run = useCallback(async (pick: () => Promise<PickedFile | null>) => {
    if (busy) return;
    if (store.demoMode) {
      openWorkspaceLibrary();
      notify.current?.(tr("chrome.pair_to_import"));
      return;
    }
    setBusy(true);
    try {
      setError("");
      const file = await pick();
      if (file === null) return;
      notify.current?.(tr("chrome.adding_file", { name: file.filename }));
      const result = await store.uploadItem({ folderId, filename: file.filename, mimeType: file.mimeType, dataBase64: file.base64Data, transferPath:file.transferPath, sizeBytes:file.sizeBytes });
      if(result.status==="failed"){setError(result.error??tr("chrome.could_not_import_file"));return;}
      notify.current?.(result.status === "uploaded" ? tr("chrome.uploaded_file", { name: file.filename })
        : tr(result.reason === "offline" ? "chrome.queued_file_offline" : "chrome.queued_file_waiting", { name: file.filename }));
    } catch (error) {
      setError(error instanceof Error ? error.message : String(error));
    } finally { setBusy(false); }
  }, [busy, store, openWorkspaceLibrary, folderId]);
  return {
    busy,
    error,clearError:()=>setError(""),
    importMedia: useCallback(() => run(pickPhotoOrVideo), [run]),
    importFile: useCallback(() => run(pickDocumentFile), [run]),
  };
}

/** Jumps between workspace views from anywhere (Info sheet, viewer) without duplicating AppFrame. */
export function useJump() {
  const prefs = useChromePrefs();
  const store = usePhoenixCore();
  const { openWorkspaceFolder, openWorkspaceSearch, openWorkspaceTagSearch, selectSection } = prefs;
  return useMemo(() => ({
    folder: (folderId: string, name: string) => openWorkspaceFolder({ folderId, name }, "replace"),
    search: (query: string, refine?: import("./refine.ts").Refine) => {
      openWorkspaceSearch(false, {
        searchQuery: query,
        ...(refine !== undefined ? { refine, colorFamily: null } : {}),
      });
    },
    /** Search narrowed to one tag: joins the include filter (`#tag ×`), leaves the text alone. */
    tag: (tag: string) => {
      openWorkspaceTagSearch(tag);
    },
    libraryColor: (family: ColorFamily) => {
      store.setColorFamily(family);
      selectSection("files");
    },
  }), [openWorkspaceFolder, openWorkspaceSearch, openWorkspaceTagSearch, selectSection, store.setColorFamily]);
}
