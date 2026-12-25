// Pure Liquid Glass surface material resolution shared by GlassSurface (ChromeGlass)
// and GlassSheetCard (kit). Free of NitroUI / React imports so fallback, variant, and
// Reduce Transparency rules are unit-tested directly under Node.

import { DARKROOM, toCss, type RGBA, type ThemeMode } from "../../theme.ts";

export type GlassVariant = "nav" | "media" | "sheet";

export interface GlassMaterialInput {
  readonly variant?: GlassVariant;
  readonly dark?: boolean;
  readonly mode: ThemeMode;
  readonly supported: boolean;
  readonly reduceTransparency: boolean;
  readonly solid?: boolean;
  readonly tint?: RGBA;
  readonly palettePanel: RGBA;
  readonly glassFill: RGBA;
}

export interface GlassMaterialResult {
  readonly useNativeGlass: boolean;
  readonly variant: GlassVariant;
  readonly effect: "clear" | "regular";
  readonly colorScheme: ThemeMode;
  /** Native UIKit glass tint color CSS string (undefined for untinted nav glass). */
  readonly tintColor?: string;
  /** Fallback background CSS string when native Liquid Glass is unavailable or disabled. */
  readonly fallbackBackground: string;
  readonly fallbackBorderColor: string;
  readonly fallbackShadowColor: string;
}

/**
 * Resolves native Liquid Glass vs solid/frosted fallback tokens for all floating surfaces
 * (nav pills, darkroom media overlays, popovers, menus, peek cards, toasts, and modal sheets).
 */
export function resolveGlassMaterial(input: GlassMaterialInput): GlassMaterialResult {
  const dark = input.dark === true;
  const variant: GlassVariant = input.variant ?? (dark ? "media" : "nav");
  const solid = input.solid === true;
  const useNativeGlass = input.supported && !input.reduceTransparency && !solid;

  const effect: "clear" | "regular" = variant === "media" ? "clear" : "regular";
  const colorScheme: ThemeMode = dark ? "dark" : input.mode;

  let tintColor: string | undefined;
  if (input.tint !== undefined) {
    tintColor = toCss(input.tint);
  } else if (input.supported) {
    if (variant === "media") {
      tintColor = "rgba(14, 14, 18, 0.38)";
    } else if (variant === "sheet") {
      tintColor = dark
        ? "rgba(24, 24, 28, 0.76)"
        : input.mode === "dark"
          ? "rgba(24, 24, 27, 0.72)"
          : "rgba(250, 250, 252, 0.78)";
    }
  }

  // When Reduce Transparency or SolidControls is active, opaque solid surfaces always take
  // precedence over translucent glass tints (only fully opaque accent fills keep their tint).
  const opaqueTint = input.tint !== undefined && input.tint.a >= 0.99 ? input.tint : undefined;
  const fallbackRgba =
    solid || input.reduceTransparency
      ? (opaqueTint ?? (dark ? DARKROOM.canvas : input.palettePanel))
      : (input.tint ?? (dark ? DARKROOM.controls : variant === "sheet" ? input.palettePanel : input.glassFill));

  const isDarkSurface = dark || input.mode === "dark";
  const fallbackBorderColor = isDarkSurface ? "rgba(255, 255, 255, 0.1)" : "rgba(0, 0, 0, 0.08)";
  const fallbackShadowColor = isDarkSurface
    ? variant === "sheet"
      ? "rgba(0, 0, 0, 0.42)"
      : "rgba(0, 0, 0, 0.22)"
    : variant === "sheet"
      ? "rgba(0, 0, 0, 0.14)"
      : "rgba(0, 0, 0, 0.06)";

  return {
    useNativeGlass,
    variant,
    effect,
    colorScheme,
    tintColor,
    fallbackBackground: toCss(fallbackRgba),
    fallbackBorderColor,
    fallbackShadowColor,
  };
}
