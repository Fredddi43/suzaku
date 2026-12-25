// Phoenix mobile design tokens (D6, D33, D34).
//
// The archive uses four main type roles
// (`13 / 16 / 17 / 32` px, zero 11/12px micro-text), Museum Alabaster and
// Obsidian Studio palettes, restrained Liquid Glass floating chrome and the
// accessibility limits shared with the desktop (`>= 44pt` touch targets, `34pt` bottom
// safe area, WCAG 2.1 AA text contrast).
//
// Colours are authored as sRGB-encoded channels plus straight alpha, exactly like the CSS
// tokens they come from. `contrastRatio` linearises those encoded channels per WCAG 2.1,
// so a token's ratio matches what a browser reports for the same CSS value. Translucency
// is resolved with `compositeOver` before measuring contrast.

/** Straight sRGB colour, channels `0..=255`, alpha `0..=1`. */
export interface RGBA {
  readonly r: number;
  readonly g: number;
  readonly b: number;
  readonly a: number;
}

/** Builds an sRGB colour from `0..=255` channels and an optional `0..=1` alpha. */
export function rgba(r: number, g: number, b: number, a = 1): RGBA {
  return { r, g, b, a };
}

/** Opaque white, used for light thumbnail backdrops and compositing tests. */
export const WHITE = rgba(255, 255, 255, 1);
/** Opaque black, used for dark thumbnail backdrops and compositing tests. */
export const BLACK = rgba(0, 0, 0, 1);
/** Fully transparent. */
export const TRANSPARENT = rgba(0, 0, 0, 0);

/**
 * Parses `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa` into an [`RGBA`]. Throws on anything
 * else so a typo in a token fails loudly instead of silently rendering black.
 */
export function parseHex(hex: string): RGBA {
  const value = hex.trim().replace(/^#/, "");
  if (!/^(?:[0-9a-fA-F]{3,4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$/.test(value)) {
    throw new Error(`invalid hex colour: ${hex}`);
  }
  const expanded =
    value.length <= 4
      ? value
          .split("")
          .map((c) => c + c)
          .join("")
      : value;
  const r = Number.parseInt(expanded.slice(0, 2), 16);
  const g = Number.parseInt(expanded.slice(2, 4), 16);
  const b = Number.parseInt(expanded.slice(4, 6), 16);
  const a =
    expanded.length === 8 ? Number.parseInt(expanded.slice(6, 8), 16) / 255 : 1;
  return rgba(r, g, b, a);
}

/** Serialises a colour as a CSS `rgba(...)` string (for NitroUI/native style props). */
export function toCss(color: RGBA): string {
  const channel = (v: number) => Math.round(Math.min(255, Math.max(0, v)));
  const alpha = Math.min(1, Math.max(0, color.a));
  return `rgba(${channel(color.r)}, ${channel(color.g)}, ${channel(color.b)}, ${Number(alpha.toFixed(4))})`;
}

/**
 * Alpha-composites `fg` over `bg` on sRGB-encoded channels (premultiplied source-over),
 * matching how the design's translucent Glass tokens blend. Works with translucent
 * backgrounds too: the result is straight (unpremultiplied) alpha and can be fed straight
 * back into [`contrastRatio`].
 */
export function compositeOver(fg: RGBA, bg: RGBA): RGBA {
  const k = bg.a * (1 - fg.a);
  const a = fg.a + k;
  if (a <= 0) return TRANSPARENT;
  return rgba(
    (fg.r * fg.a + bg.r * k) / a,
    (fg.g * fg.a + bg.g * k) / a,
    (fg.b * fg.a + bg.b * k) / a,
    a,
  );
}

/** WCAG 2.1 relative luminance of an sRGB-encoded colour (alpha ignored). */
export function relativeLuminance(color: RGBA): number {
  const linear = (v: number) => {
    const c = Math.min(1, Math.max(0, v / 255));
    return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b);
}

/**
 * WCAG 2.1 contrast ratio: `(L1 + 0.05) / (L2 + 0.05)`. Both colours are expected to be
 * opaque; composite any translucency with [`compositeOver`] first.
 */
export function contrastRatio(fg: RGBA, bg: RGBA): number {
  const l1 = relativeLuminance(fg);
  const l2 = relativeLuminance(bg);
  const lighter = Math.max(l1, l2);
  const darker = Math.min(l1, l2);
  return (lighter + 0.05) / (darker + 0.05);
}

/** WCAG 2.1 AA minimum contrast for normal text. */
export const WCAG_AA_NORMAL_TEXT = 4.5;
/** WCAG 2.1 AA minimum contrast for large text (>= 18pt regular / 14pt bold). */
export const WCAG_AA_LARGE_TEXT = 3;
/** WCAG 2.1 AAA minimum contrast for normal text. */
export const WCAG_AAA_NORMAL_TEXT = 7;

/**
 * Asserts an opaque foreground reaches `min` contrast on an opaque background. Throws with
 * a readable message so theme tests fail with the offending token pair named.
 */
export function assertContrastAA(
  fg: RGBA,
  bg: RGBA,
  label: string,
  min = WCAG_AA_NORMAL_TEXT,
): void {
  const ratio = contrastRatio(fg, bg);
  if (ratio < min) {
    throw new Error(
      `${label}: contrast ${ratio.toFixed(2)}:1 is below the required ${min}:1`,
    );
  }
}

/* ---------------------------------------------------------------------------------------
 * Strict 4-size mobile type scale (D34)
 * 13px meta/chips/section headers, 16px body/rows/buttons, 17px nav titles & search input,
 * 32px top-level screen titles. The native renderer uses the system typeface.
 * ------------------------------------------------------------------------------------- */

export type TypeRole = "meta" | "body" | "title" | "hero";

export interface TypeToken {
  readonly sizePx: number;
  readonly lineHeight: number;
  readonly weight: 400 | 500 | 600 | 700;
  readonly letterSpacingEm: number;
}

/** The only four mobile type sizes, ascending. */
export const MOBILE_TYPE_SIZES_PX = [13, 16, 17, 32] as const;

/** Directory and gallery typography. */
export const MOBILE_TYPE_SCALE = {
  /** Section headers, chips and meta rows. */
  meta: { sizePx: 13, lineHeight: 1.35, weight: 500, letterSpacingEm: 0 },
  /** Body copy, list rows and buttons. */
  body: { sizePx: 16, lineHeight: 1.31, weight: 400, letterSpacingEm: 0 },
  /** Navigation titles and the search input. */
  title: { sizePx: 17, lineHeight: 1.28, weight: 600, letterSpacingEm: -0.012 },
  /** Top-level screen titles. */
  hero: { sizePx: 32, lineHeight: 1.15, weight: 700, letterSpacingEm: -0.02 },
} as const satisfies Record<TypeRole, TypeToken>;

/** Media weights used by the scale. */
export const MOBILE_FONT_WEIGHTS = {
  regular: 400,
  medium: 500,
  semibold: 600,
} as const;

/** Icon sizes: 16px in tight rows, 20px default, 22px for hero affordances. */
export const MOBILE_ICON_SIZES_PX = { small: 16, regular: 20, large: 22 } as const;

/** Pure Geist with platform fallbacks; no other family ships in the mobile app. */
export const MOBILE_FONT_FAMILY =
  '"Geist", -apple-system, BlinkMacSystemFont, system-ui, sans-serif';

/* ---------------------------------------------------------------------------------------
 * Accessibility + Liquid Glass layout constants
 * ------------------------------------------------------------------------------------- */

/** Minimum touch target on every interactive control (D33/D34). */
export const MIN_TOUCH_TARGET_PT = 44;
/** Home-indicator safe area that floating chrome and content must clear. */
export const BOTTOM_SAFE_AREA_PT = 34;
/** Legacy dock fixture only. Runtime spacing comes from contentRect. */
export const ASSISTANT_COMPOSER_BOTTOM_PT = 104;

/**
 * Restrained Liquid Glass tokens (floating chrome only; content cards stay solid).
 * `backdropBlur` is the mobile workspace's 20px blur budget.
 */
export const LIQUID_GLASS = {
  backdropBlur: 20,
  saturation: 1.85,
  /** The glass gradient's translucent range, as authored in the CSS tokens. */
  surfaceAlphaRange: { min: 0.94, max: 0.94 },
  /** Specular top rim thickness. */
  specularRimPt: 1,
  /** Minimum contrast for text rendered directly on glass. */
  minTextContrast: WCAG_AA_NORMAL_TEXT,
  /** Bottom tab dock geometry (393pt reference viewport). */
  dock: {
    sideInsetPt: 16,
    bottomOffsetPt: BOTTOM_SAFE_AREA_PT,
    heightPt: 58,
    radiusPt: 29,
    tabHeightPt: 48,
    tabRadiusPt: 24,
    searchDiameterPt: 58,
    gapPt: 10,
    paddingPt: 4,
  },
} as const;

/* ---------------------------------------------------------------------------------------
 * Palettes
 * ------------------------------------------------------------------------------------- */

export interface Palette {
  readonly sidebar: RGBA;
  readonly row: RGBA;
  readonly chip: RGBA;
  readonly hairStrong: RGBA;
  readonly accentSoft: RGBA;
  readonly danger: RGBA;
  readonly online: RGBA;
  readonly warn: RGBA;
  readonly room: RGBA;
  readonly drawerScrim: RGBA;
  /** Stage behind the phone (only used by device mockups). */
  readonly stageBg: RGBA;
  /** App canvas. */
  readonly bg: RGBA;
  /** Solid content panel / card. */
  readonly panel: RGBA;
  /** Pressed/quiet control fill. */
  readonly ctl: RGBA;
  /** Stronger control fill. */
  readonly ctlStrong: RGBA;
  /** Hairline border/divider. */
  readonly hair: RGBA;
  /** Outline around images so white thumbnails stay legible. */
  readonly imgOutline: RGBA;
  /** Primary ink. */
  readonly text: RGBA;
  /** Secondary ink. */
  readonly text2: RGBA;
  /** Tertiary ink. */
  readonly text3: RGBA;
  /** Text over a dark scrim. */
  readonly onScrim: RGBA;
  /** Selected chip fill. */
  readonly chipSelectedBg: RGBA;
  /** Selected chip text. */
  readonly chipSelectedFg: RGBA;
  /** Accent ink (links, focus, active glyphs). */
  readonly accent: RGBA;
  /** Accent fill for primary actions and the active Search circle. */
  readonly accentFill: RGBA;
  /** Text on the accent fill. */
  readonly onAccent: RGBA;
  /** Rating star. */
  readonly star: RGBA;
  /** Destructive / heart. */
  readonly heart: RGBA;
  /** Offline / sync affordance. */
  readonly offline: RGBA;
  /** Media cell placeholder behind thumbnails. */
  readonly cell: RGBA;
  /** Modal/fullscreen scrim. */
  readonly scrim: RGBA;
}

export interface GlassTokens {
  /** Top stop of the dock/search gradient. */
  readonly backgroundTop: RGBA;
  /** Bottom stop of the dock/search gradient. */
  readonly backgroundBottom: RGBA;
  /** Representative midpoint used for compositing and contrast measurement. */
  readonly fill: RGBA;
  /** Glass border hairline. */
  readonly border: RGBA;
  /** Specular top rim CSS shadow plus the highlight colour it paints. */
  readonly specularRim: string;
  readonly specularRimColor: RGBA;
  /** Outer/ambient shadow CSS. */
  readonly shadow: string;
  /** Fill for the active dock tab pill. */
  readonly tabActive: RGBA;
  /** High-contrast text on glass. */
  readonly textPrimary: RGBA;
  /** Secondary text on glass; still clears AA. */
  readonly textSecondary: RGBA;
}

export interface MobileTheme {
  readonly mode: ThemeMode;
  readonly palette: Palette;
  readonly glass: GlassTokens;
}

export type ThemeMode = "dark" | "light";

export const DARKROOM = {
  canvas: BLACK,
  controls: rgba(17, 17, 19, 0.94),
  text: WHITE,
  secondary: parseHex("#D1D1D6"),
  accent: parseHex("#FF896C"),
  track: rgba(255, 255, 255, 0.22),
  buffered: rgba(255, 255, 255, 0.42),
  badge: rgba(0, 0, 0, 0.68),
} as const;

function studio(mode: ThemeMode): MobileTheme {
  const dark = mode === "dark";
  const color = (obsidian: string, alabaster: string) => parseHex(dark ? obsidian : alabaster);
  const divider = (alpha: number) => (dark ? rgba(255, 255, 255, alpha) : rgba(0, 0, 0, alpha));
  const accent = color("#FF896C", "#AC3217");
  const bg = color("#171719", "#FAFAFA");
  const panel = color("#242426", "#FFFFFF");
  const text = color("#F7F7F8", "#1C1C1E");
  const text2 = color("#C1C1C6", "#525257");
  const danger = color("#FF8496", "#B91C3D");
  const online = color("#2DD4BF", "#007364");
  const palette: Palette = {
    stageBg: bg,
    bg,
    sidebar: color("#1C1C1F", "#F4F4F6"),
    panel, row: panel, cell: color("#202023", "#F0F0F2"), chip: color("#303033", "#EFEFF2"),
    ctl: dark ? parseHex("#2C2C2F") : divider(0.05),
    ctlStrong: dark ? parseHex("#3A3A3E") : divider(0.09),
    hair: divider(dark ? 0.1 : 0.09), hairStrong: divider(dark ? 0.16 : 0.15),
    imgOutline: { ...(dark ? WHITE : BLACK), a: 0.1 },
    text, text2, text3: color("#A6A6AD", "#626268"), onScrim: WHITE,
    chipSelectedBg: text, chipSelectedFg: panel,
    accent, accentSoft: { ...accent, a: dark ? 0.13 : 0.1 }, accentFill: parseHex("#B6371A"), onAccent: WHITE,
    star: color("#FFD60A", "#905D00"), danger, heart: danger, online, offline: online,
    warn: color("#FBBF24", "#924000"), room: DARKROOM.canvas,
    scrim: rgba(0, 0, 0, 0.68), drawerScrim: rgba(0, 0, 0, dark ? 0.44 : 0.24),
  };
  const fill = { ...color("#1C1C1E", "#FFFFFF"), a: 0.94 };
  const border = divider(dark ? 0.14 : 0.09);
  return { mode, palette, glass: {
    fill, border, backgroundTop: fill, backgroundBottom: fill,
    specularRim: "", specularRimColor: border, shadow: "", tabActive: panel,
    textPrimary: text, textSecondary: text2,
  }};
}

export const MOBILE_THEMES: Readonly<Record<ThemeMode, MobileTheme>> = {
  light: studio("light"), dark: studio("dark"),
};

export function resolveTheme(choice: import("./ui/studioContracts.ts").ThemeChoice, system: ThemeMode): MobileTheme {
  return MOBILE_THEMES[choice === "system" ? system : choice];
}

/** Both supported theme modes, in test/iteration order. */
export const MOBILE_THEME_NAMES = ["light", "dark"] as const;

/** Resolves a theme by mode. */
export function themeFor(mode: ThemeMode): MobileTheme {
  return MOBILE_THEMES[mode];
}

/**
 * Glass surface as it renders over a backdrop (e.g. a white or black thumbnail behind the
 * floating dock). Feed the result to [`contrastRatio`] with a glass text token.
 */
export function glassSurfaceOver(theme: MobileTheme, backdrop: RGBA): RGBA {
  return compositeOver(theme.glass.fill, backdrop);
}

/** Contrast of a glass text token over a backdrop thumbnail, after compositing the glass. */
export function glassTextContrast(
  theme: MobileTheme,
  backdrop: RGBA,
  role: "primary" | "secondary" = "primary",
): number {
  const surface = glassSurfaceOver(theme, backdrop);
  const ink = role === "primary" ? theme.glass.textPrimary : theme.glass.textSecondary;
  return contrastRatio(ink, surface);
}

/**
 * Verifies the palette's accessibility contract: body ink on canvas/panel, high-contrast
 * glass text over the worst-case white and black thumbnails, selected chips and the accent
 * fill all clear WCAG 2.1 AA. Throws on the first failing pair.
 */
export function assertThemeContrast(theme: MobileTheme): void {
  const { palette, glass } = theme;
  const mode = theme.mode;
  for (const surface of [palette.sidebar, compositeOver(palette.accentSoft, palette.sidebar)]) {
    for (const ink of [palette.text, palette.text2, palette.text3, palette.accent]) {
      assertContrastAA(ink, surface, mode + " sidebar ink");
    }
    for (const ink of [palette.online, palette.warn, palette.danger, palette.star]) {
      assertContrastAA(ink, surface, mode + " status glyph", 3);
    }
  }
  assertContrastAA(palette.text, palette.bg, `${mode} text on canvas`);
  assertContrastAA(palette.text, palette.panel, `${mode} text on panel`);
  assertContrastAA(palette.text2, palette.bg, `${mode} secondary text on canvas`);
  assertContrastAA(palette.text2, palette.panel, `${mode} secondary text on panel`);
  assertContrastAA(palette.text3, palette.bg, `${mode} tertiary text on canvas`);
  assertContrastAA(palette.text3, palette.panel, `${mode} tertiary text on panel`);
  assertContrastAA(palette.onAccent, palette.accentFill, `${mode} text on accent`);
  assertContrastAA(
    palette.chipSelectedFg,
    palette.chipSelectedBg,
    `${mode} selected chip text`,
  );

  for (const [name, backdrop] of [
    ["white", WHITE],
    ["black", BLACK],
  ] as const) {
    const surface = glassSurfaceOver(theme, backdrop);
    assertContrastAA(
      glass.textPrimary,
      surface,
      `${mode} glass primary text over ${name}`,
    );
    assertContrastAA(
      glass.textSecondary,
      surface,
      `${mode} glass secondary text over ${name}`,
    );
  }
}

/**
 * Verifies the mobile layout contract: the 4-size scale is exactly `13/16/17/32`, the
 * touch target floor is `44pt`, and the bottom safe area is `34pt` with the assistant
 * composer clear of the dock.
 */
export function assertLayoutContract(): void {
  if (MOBILE_TYPE_SIZES_PX.length !== 4) {
    throw new Error("mobile type scale must have exactly four sizes");
  }
  for (let i = 1; i < MOBILE_TYPE_SIZES_PX.length; i += 1) {
    const previous = MOBILE_TYPE_SIZES_PX[i - 1];
    const current = MOBILE_TYPE_SIZES_PX[i];
    if (previous === undefined || current === undefined || current <= previous) {
      throw new Error("mobile type scale must be strictly ascending");
    }
  }
  if (Math.min(...MOBILE_TYPE_SIZES_PX) < 13) {
    throw new Error("mobile type scale must not use 11px/12px micro-text");
  }
  if (MIN_TOUCH_TARGET_PT < 44) {
    throw new Error("touch targets must be at least 44pt");
  }
  if (BOTTOM_SAFE_AREA_PT < 34) {
    throw new Error("bottom safe area must be at least 34pt");
  }
  const dockTop = LIQUID_GLASS.dock.bottomOffsetPt + LIQUID_GLASS.dock.heightPt;
  if (ASSISTANT_COMPOSER_BOTTOM_PT < dockTop) {
    throw new Error("assistant composer must sit clear above the dock");
  }
}
