//! Suzaku desktop design tokens. Roles distinguish reading text, compact controls and
//! fixed line boxes used for virtualised media rows.
//!
//! `rune::Color` stores **linear light** channels (`Color::hex` applies sRGB encoding on output
//! and `Color::luminance` weights linear channels directly). [`rgba`] therefore converts CSS
//! sRGB byte tokens (`0..=255`) into linear light so rendered pixels match the design tokens
//! faithfully.

use rune::{Color, TextStyle};

/// Shared shell geometry, in logical points.
pub const DOCK_INSET: f32 = 5.0;
pub const HANDLE_WIDTH: f32 = 4.0;
pub const GAP_INLINE: f32 = 6.0;
pub const GAP_ROW: f32 = 8.0;
pub const PAD_PANEL: f32 = 12.0;
pub const PAD_CARD: f32 = 16.0;
pub const RADIUS_BADGE: f32 = 4.0;
pub const RADIUS_SMALL: f32 = 6.0;
pub const RADIUS_CONTROL: f32 = 8.0;
pub const RADIUS_PANEL: f32 = 12.0;
pub const RADIUS_MODAL: f32 = 16.0;
pub const ICON_INLINE: f32 = 14.0;
pub const ICON_ROW: f32 = 16.0;
pub const ICON_TOOL: f32 = 18.0;
pub const CONTROL_HEIGHT: f32 = 30.0;
pub const TYPE_PANEL_HEADING: TextStyle = TYPE_SUBHEAD;
pub const TYPE_SEARCH: TextStyle = TextStyle::new(15.0, 400.0);
pub const TYPE_COLLECTION: TextStyle = TextStyle::new(24.0, 650.0);
pub const TYPE_CAPTION: TextStyle = TextStyle {
    line_height: 13.75,
    ..TYPE_META_MEDIUM
};
pub const TYPE_ROW_COUNT: TextStyle = TYPE_META_TABULAR;
pub const TYPE_HINT: TextStyle = TYPE_META;

/// Rune reduces motion at the scene level. These curves keep dismissal quicker
/// than appearance and never animate layout or delay input.
pub const FEEDBACK: rune::Spring = rune::Spring::new(0.11, 0.0);
pub const APPEAR: rune::Spring = rune::Spring::new(0.18, 0.0);
pub const DISMISS: rune::Spring = rune::Spring::new(0.14, 0.0);

/// Compact desktop micro labels (`11px`): uppercase section headers, media badges, table labels,
/// status counts and dense tag chips.
pub const TYPE_MICRO: TextStyle = TextStyle::new(11.0, 400.0);
pub const TYPE_MICRO_MEDIUM: TextStyle = TextStyle::new(11.0, 500.0);
pub const TYPE_MICRO_SEMIBOLD: TextStyle = TextStyle::new(11.0, 600.0);
/// Micro label with tabular figures so stacked counts, durations and dimensions align vertically.
pub const TYPE_MICRO_TABULAR: TextStyle = TYPE_MICRO.features("'tnum' 1");
/// Tight single-line micro control labels (`line_height = font_size`) for badges and compact chips.
pub const TYPE_MICRO_CONTROL: TextStyle = TextStyle {
    line_height: 11.0,
    ..TYPE_MICRO_MEDIUM
};

/// Desktop metadata and secondary labels (`12px`): filter chips, property values, set subtext.
pub const TYPE_META: TextStyle = TextStyle::new(12.0, 400.0);
pub const TYPE_META_MEDIUM: TextStyle = TextStyle::new(12.0, 500.0);
pub const TYPE_META_SEMIBOLD: TextStyle = TextStyle::new(12.0, 600.0);
pub const TYPE_META_TABULAR: TextStyle = TYPE_META.features("'tnum' 1");
pub const TYPE_META_MEDIUM_TABULAR: TextStyle = TYPE_META_MEDIUM.features("'tnum' 1");
/// Readable tag pills & inspector property typography (`12.5px`).
pub const TYPE_TAG: TextStyle = TextStyle {
    line_height: 13.0,
    ..TextStyle::new(12.5, 500.0)
};
pub const TYPE_PROP_LABEL: TextStyle = TextStyle::new(12.5, 400.0);
pub const TYPE_PROP_VALUE: TextStyle = TextStyle::new(12.5, 500.0).features("'tnum' 1");
/// Tight single-line control labels (`line_height = font_size`) so text in toolbar buttons,
/// segmented switches and chips centres optically without descender leading bias.
pub const TYPE_CONTROL: TextStyle = TextStyle {
    line_height: 12.0,
    ..TYPE_META
};
pub const TYPE_CONTROL_MEDIUM: TextStyle = TextStyle {
    line_height: 12.0,
    ..TYPE_META_MEDIUM
};
/// Primary desktop UI copy (`13px`): sidebar rows, breadcrumbs, set titles, palette rows.
pub const TYPE_BODY: TextStyle = TextStyle::new(13.0, 400.0);
/// Medium body weight (500) for emphasized rows without a size step.
pub const TYPE_BODY_MEDIUM: TextStyle = TextStyle::new(13.0, 500.0);
/// Semibold body weight (600) for active breadcrumbs, section headers and brand name (`13px`).
pub const TYPE_BODY_SEMIBOLD: TextStyle = TextStyle::new(13.0, 600.0);
pub const TYPE_BODY_TABULAR: TextStyle = TYPE_BODY_MEDIUM.features("'tnum' 1");
pub const TYPE_CONTROL_LG: TextStyle = TextStyle {
    line_height: 13.0,
    ..TYPE_BODY_MEDIUM
};
/// Subfolder/set card titles, inspector section headers, and settings card titles (`14px` semibold).
pub const TYPE_SUBHEAD: TextStyle = TextStyle::new(14.0, 600.0);
/// Inspector item name and modal headers (`16px` semibold).
pub const TYPE_TITLE: TextStyle = TextStyle::new(16.0, 600.0);
/// Empty-state & studio hero display title (`20px` semibold).
pub const TYPE_DISPLAY_SM: TextStyle = TextStyle::new(20.0, 600.0);

/// Shared desktop chrome heights so top and bottom hairlines run continuously across every pane,
/// sized for crisp 16–18 px desktop icons.
pub const TOOLBAR_HEIGHT: f32 = 44.0;
pub const FILTER_BAR_HEIGHT: f32 = 34.0;
pub const STATUS_BAR_HEIGHT: f32 = 34.0;
/// Every glyph in the sidebar's status footer (library folder, activity spinner, lock, pairing,
/// settings) is drawn at this one size.
pub const STATUS_ICON: f32 = 16.0;

/// Dark and light palettes for a native split-pane desktop media browser (quiet neutral
/// surfaces, crisp 1 px hairline dividers and opaque tonal steps tuned for Rune's linear-light
/// compositor).
#[derive(Debug, Clone, Copy)]
pub struct PhoenixTheme {
    pub dark: bool,
    /// Window base background (`#111114` dark / `#f4f4f3` light).
    pub bg: Color,
    /// Main media grid canvas (`#101013` dark / `#ffffff` light).
    pub surface: Color,
    /// Elevated toolbar / filter bar / popover surface (`#1c1c21` dark / `#fafaf9` light).
    pub surface_elevated: Color,
    /// Docked sidebar, toolbar, status bar and inspector chrome (`#16161a` dark / `#f6f6f5` light).
    pub sidebar: Color,
    /// Recessed inspector preview matte & assistant plan card (`#1a1a1f` dark / `#f1f1ef` light).
    pub card: Color,
    /// Flat desktop tag chip surface (`#24242b` dark / `#efefed` light).
    pub chip: Color,
    /// Subtle control fill for inputs, keycaps and secondary buttons.
    pub ctl: Color,
    /// Stronger control track / hover fill.
    pub ctl_strong: Color,
    /// Row hover fill.
    pub hover: Color,
    /// Active/selected row fill.
    pub selrow: Color,
    /// Translucent overlay surface (viewer chrome & dark overlays).
    pub glass_bg: Color,
    /// Primary text on overlay chrome.
    pub glass_text_primary: Color,
    /// Secondary text on overlay chrome.
    pub glass_text_secondary: Color,
    /// Hairline borders / split-pane dividers.
    pub border: Color,
    /// Stronger card hover rim / focused input border.
    pub border_strong: Color,
    /// 1 px outline around thumbnails & avatars.
    pub img_outline: Color,
    /// Primary ink.
    pub text_primary: Color,
    /// Secondary ink.
    pub text_secondary: Color,
    /// Tertiary ink (labels, counts, muted hints — clears WCAG AA on chrome and controls).
    pub text_tertiary: Color,
    /// Accent stroke, ring or dot.
    pub accent: Color,
    /// Background for buttons with white text.
    pub accent_fill: Color,
    /// White ink on filled accent controls.
    pub on_accent: Color,
    /// Brand flame badge background.
    pub mark_bg: Color,
    /// Brand flame badge glyph.
    pub mark_fg: Color,
    /// Star / rating color.
    pub star: Color,
    /// Heart / destructive red.
    pub destructive: Color,
    /// Focus / selection ring.
    pub selection: Color,
    /// Tag-group clothing color.
    pub tag_clothing: Color,
    /// Tag-group hair color.
    pub tag_hair: Color,
    /// Empty thumbnail cell fill.
    pub cell: Color,
    /// Dark translucent pill scrim over media.
    pub scrim: Color,
    /// Crisp white ink on media scrims.
    pub on_scrim: Color,
    /// Filter-strip chip icon accents, one hue per filter kind so the strip scans at a glance.
    pub chip_color: Color,
    pub chip_tag: Color,
    pub chip_folder: Color,
    pub chip_shape: Color,
    pub chip_rating: Color,
    pub chip_type: Color,
}

fn is_color_dark(c: Color) -> bool {
    // Linear RGB relative luminance (ITU-R BT.709): 0.18 linear ≈ 0.46 sRGB midpoint.
    (0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b) < 0.18
}

impl PhoenixTheme {
    /// A non-text selection mark has to stand out even under the pointer.
    pub fn list_indicator(&self) -> Color {
        let selected = composite_over(self.selrow, self.surface);
        if [
            selected,
            composite_over(self.hover, self.surface),
            self.surface,
        ]
        .into_iter()
        .all(|bg| contrast_ratio(self.selection, bg) >= 3.0)
        {
            self.selection
        } else {
            self.text_primary
        }
    }

    pub fn readable_surface(&self, surface: Color) -> bool {
        [self.text_primary, self.text_secondary, self.text_tertiary]
            .into_iter()
            .all(|ink| contrast_ratio(ink, surface) >= 4.5)
    }

    /// Reading surfaces retain the current preset, including OLED and custom themes.
    pub fn menu_surface(&self) -> Color {
        self.surface_elevated.alpha(0.97)
    }

    /// Preserve custom selection colours on borders. Small labels need a
    /// readable alternative on the surface they are actually painted over.
    pub fn accent_ink(&self, background: Color) -> Color {
        if contrast_ratio(self.accent, background) >= 4.5 {
            self.accent
        } else {
            self.text_primary
        }
    }

    /// Parses `#RRGGBB` or `RRGGBB` (case-insensitive) into a linear `rune::Color`.
    pub fn parse_hex_color(raw: &str) -> Option<Color> {
        let (r, g, b) = parse_hex_rgb(raw)?;
        Some(rgba(r, g, b, 1.0))
    }

    /// The photographic workspace. The neutral surround lets the work supply the
    /// colour. Reserve the mark's vermilion for navigation and the current frame.
    pub fn studio(dark: bool) -> Self {
        let mut t = Self::for_mode(dark);
        if dark {
            t.bg = rgba(10, 10, 11, 1.0);
            t.sidebar = rgba(22, 22, 24, 1.0);
            t.surface = rgba(30, 30, 32, 1.0);
            t.surface_elevated = rgba(40, 40, 43, 1.0);
            t.card = rgba(37, 37, 40, 1.0);
            t.chip = rgba(52, 52, 55, 1.0);
            t.ctl = rgba(42, 42, 45, 1.0);
            t.ctl_strong = rgba(61, 61, 65, 1.0);
            t.hover = rgba(49, 49, 52, 1.0);
            t.glass_bg = rgba(26, 26, 28, 0.94);
            t.text_primary = rgba(249, 248, 246, 1.0);
            t.text_secondary = rgba(209, 207, 205, 1.0);
            t.text_tertiary = rgba(178, 177, 181, 1.0);
            t.accent = rgba(255, 133, 100, 1.0);
        } else {
            t.bg = rgba(224, 221, 216, 1.0);
            t.sidebar = rgba(244, 242, 239, 1.0);
            t.surface = rgba(253, 252, 250, 1.0);
            t.surface_elevated = rgba(255, 255, 255, 1.0);
            t.card = rgba(246, 244, 241, 1.0);
            t.chip = rgba(237, 234, 230, 1.0);
            t.glass_bg = rgba(255, 254, 252, 0.94);
            t.text_primary = rgba(31, 29, 28, 1.0);
            t.text_secondary = rgba(75, 72, 70, 1.0);
            t.text_tertiary = rgba(94, 91, 89, 1.0);
            t.accent = rgba(172, 50, 23, 1.0);
        }
        t.glass_text_secondary = t.text_secondary;
        t.accent_fill = rgba(182, 55, 26, 1.0);
        t.selection = t.accent;
        t.selrow = t.accent.alpha(0.09);
        t.cell = t.card;
        t
    }

    /// Resolves the live desktop theme from `state.dark` plus `state.prefs` (ThemePreset +
    /// custom accent/background/surface hex overrides).
    pub fn from_state(state: &crate::state::DesktopState) -> Self {
        use crate::state::ThemePreset;
        let preset = state.prefs.theme_preset.in_mode(state.dark);
        let mut t = if matches!(
            preset,
            ThemePreset::ObsidianStudio | ThemePreset::MuseumAlabaster | ThemePreset::OledMidnight
        ) {
            Self::studio(state.dark)
        } else {
            Self::for_mode(state.dark)
        };
        match preset {
            ThemePreset::ObsidianStudio | ThemePreset::MuseumAlabaster => {}
            ThemePreset::MidnightSlate => {
                t.bg = rgba(8, 13, 25, 1.0);
                t.sidebar = rgba(12, 18, 34, 1.0);
                t.surface = rgba(16, 24, 43, 1.0);
                t.surface_elevated = rgba(23, 34, 58, 1.0);
                t.card = rgba(21, 31, 54, 1.0);
                t.accent = rgba(56, 189, 248, 1.0);
                t.accent_fill = rgba(2, 132, 199, 1.0);
                t.selection = t.accent;
            }
            ThemePreset::WarmDarkroom => {
                t.bg = rgba(14, 12, 10, 1.0);
                t.sidebar = rgba(20, 17, 15, 1.0);
                t.surface = rgba(26, 23, 20, 1.0);
                t.surface_elevated = rgba(36, 32, 28, 1.0);
                t.card = rgba(32, 28, 24, 1.0);
                t.selrow = rgba(66, 48, 26, 1.0);
                t.accent = rgba(245, 158, 11, 1.0);
                t.accent_fill = rgba(217, 119, 6, 1.0);
                t.selection = t.accent;
            }
            ThemePreset::OledBlack => {
                t.bg = rgba(0, 0, 0, 1.0);
                t.sidebar = rgba(4, 4, 6, 1.0);
                t.surface = rgba(9, 9, 12, 1.0);
                t.surface_elevated = rgba(16, 16, 21, 1.0);
                t.card = rgba(14, 14, 18, 1.0);
                t.border = rgba(255, 255, 255, 0.10);
            }
            ThemePreset::OledMidnight => {
                t.bg = rgba(0, 0, 0, 1.0);
                t.sidebar = rgba(7, 7, 8, 1.0);
                t.surface = rgba(12, 12, 14, 1.0);
                t.surface_elevated = rgba(26, 26, 29, 1.0);
                t.card = rgba(20, 20, 22, 1.0);
                t.cell = t.card;
                t.ctl = t.surface_elevated;
                t.border = rgba(255, 255, 255, 0.12);
            }
            ThemePreset::NordicNight => {
                t.bg = rgba(27, 32, 41, 1.0);
                t.sidebar = rgba(33, 39, 50, 1.0);
                t.surface = rgba(40, 47, 60, 1.0);
                t.surface_elevated = rgba(49, 58, 74, 1.0);
                t.card = rgba(45, 53, 67, 1.0);
                t.selrow = rgba(48, 62, 82, 1.0);
                t.accent = rgba(136, 192, 208, 1.0);
                t.accent_fill = rgba(94, 129, 172, 1.0);
                t.selection = t.accent;
            }
            ThemePreset::WarmPaper => {
                t.bg = rgba(238, 233, 224, 1.0);
                t.sidebar = rgba(245, 241, 234, 1.0);
                t.surface = rgba(252, 250, 246, 1.0);
                t.surface_elevated = rgba(248, 245, 239, 1.0);
                t.card = rgba(244, 240, 233, 1.0);
                t.selrow = rgba(217, 119, 6, 0.13);
                t.accent = rgba(217, 119, 6, 1.0);
                t.accent_fill = rgba(180, 83, 9, 1.0);
                t.selection = t.accent;
            }
            ThemePreset::SoftSlateLight => {
                t.bg = rgba(226, 232, 240, 1.0);
                t.sidebar = rgba(235, 240, 247, 1.0);
                t.surface = rgba(248, 250, 252, 1.0);
                t.surface_elevated = rgba(241, 245, 249, 1.0);
                t.card = rgba(238, 242, 248, 1.0);
                t.selrow = rgba(79, 70, 229, 0.12);
                t.accent = rgba(79, 70, 229, 1.0);
                t.accent_fill = rgba(67, 56, 202, 1.0);
                t.selection = t.accent;
            }
        }
        if let Some(accent) = Self::parse_hex_color(&state.prefs.accent_hex) {
            t.accent = accent;
            t.accent_fill = accent;
            t.selection = accent;
            t.selrow = accent.alpha(if state.dark { 0.22 } else { 0.13 });
        }
        if let Some(bg) = Self::parse_hex_color(&state.prefs.custom_bg_hex)
            && is_color_dark(bg) == state.dark
        {
            t.bg = bg;
            t.sidebar = bg;
        }
        if let Some(surface) = Self::parse_hex_color(&state.prefs.custom_surface_hex)
            && is_color_dark(surface) == state.dark
        {
            t.surface = surface;
        }
        t.ensure_action_contrast();
        t
    }

    pub fn ensure_action_contrast(&mut self) {
        let t = self;
        // Keep the chosen accent for rings and glyphs. For filled buttons,
        // darken only as far as necessary to support white text (WCAG AA).
        let luma = t.accent_fill.luminance();
        let max_luma = (1.05 / 4.51 - 0.05) / 1.10;
        if luma > max_luma {
            let factor = max_luma / luma;
            t.accent_fill.r *= factor;
            t.accent_fill.g *= factor;
            t.accent_fill.b *= factor;
        }
    }

    /// Keep the neutral dark surround while following the user's accent in every window.
    pub fn viewer(self) -> Self {
        let mut room = Self::studio(true);
        room.accent = self.accent;
        // Keep shortcut text legible even with a white accent and a bright photo behind the menu.
        let opacity = 0.04 / self.accent.luminance().max(0.25);
        room.selrow = self.accent.alpha(opacity);
        room.selection = self.selection;
        room.accent_fill = self.accent_fill;
        room
    }

    pub fn action_hover(&self) -> Color {
        composite_over(Color::BLACK.alpha(0.12), self.accent_fill)
    }

    pub fn info_tag(&self, name: &str, group: &str) -> TagPillColors {
        let mut pal = tag_pill_palette(name, group, None, self.dark);
        pal.fill = pal.fill.alpha(if self.dark { 0.055 } else { 0.065 });
        pal.border = pal.border.alpha(0.20);
        let muted = composite_over(pal.ink.alpha(0.45), self.text_secondary);
        let bg = composite_over(pal.fill, self.sidebar);
        pal.ink = if contrast_ratio(muted, bg) >= 4.5 {
            muted
        } else {
            self.text_primary
        };
        pal
    }

    pub fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                // Obsidian Studio: distinct 3-tier perceptual separation (obsidian chassis →
                // recessed rail → elevated slate gallery canvas → floating glass island).
                bg: rgba(6, 7, 10, 1.0),
                surface: rgba(16, 19, 27, 1.0),
                surface_elevated: rgba(25, 29, 40, 1.0),
                sidebar: rgba(11, 13, 19, 1.0),
                card: rgba(22, 26, 36, 1.0),
                chip: rgba(31, 36, 49, 1.0),
                ctl: rgba(28, 33, 46, 1.0),
                ctl_strong: rgba(40, 47, 64, 1.0),
                hover: rgba(27, 32, 45, 1.0),
                selrow: rgba(30, 42, 66, 1.0),
                glass_bg: rgba(14, 17, 26, 0.92),
                glass_text_primary: rgba(245, 247, 252, 1.0),
                glass_text_secondary: rgba(216, 222, 236, 1.0),
                border: rgba(255, 255, 255, 0.08),
                border_strong: rgba(255, 255, 255, 0.15),
                img_outline: rgba(255, 255, 255, 0.10),
                text_primary: rgba(245, 247, 252, 1.0),
                text_secondary: rgba(186, 194, 212, 1.0),
                text_tertiary: rgba(164, 172, 192, 1.0),
                accent: rgba(91, 155, 255, 1.0),
                accent_fill: rgba(37, 99, 235, 1.0),
                on_accent: rgba(255, 255, 255, 1.0),
                mark_bg: rgba(245, 247, 252, 1.0),
                mark_fg: rgba(11, 13, 19, 1.0),
                star: rgba(251, 191, 36, 1.0),
                destructive: rgba(251, 79, 104, 1.0),
                selection: rgba(91, 155, 255, 1.0),
                tag_clothing: rgba(45, 212, 191, 1.0),
                tag_hair: rgba(129, 140, 248, 1.0),
                cell: rgba(22, 26, 36, 1.0),
                scrim: rgba(7, 9, 14, 0.84),
                on_scrim: rgba(255, 255, 255, 1.0),
                chip_color: rgba(244, 114, 182, 1.0),
                chip_tag: rgba(96, 165, 250, 1.0),
                chip_folder: rgba(251, 191, 36, 1.0),
                chip_shape: rgba(52, 211, 153, 1.0),
                chip_rating: rgba(251, 146, 60, 1.0),
                chip_type: rgba(167, 139, 250, 1.0),
            }
        } else {
            Self {
                dark: false,
                // Museum Alabaster: cool stone chassis, calm alabaster rail, pure gallery
                // light-table canvas, crisp optical image rings, and sapphire selection.
                bg: rgba(232, 235, 241, 1.0),
                surface: rgba(255, 255, 255, 1.0),
                surface_elevated: rgba(248, 249, 252, 1.0),
                sidebar: rgba(239, 241, 246, 1.0),
                card: rgba(243, 245, 250, 1.0),
                chip: rgba(236, 239, 246, 1.0),
                ctl: rgba(15, 23, 42, 0.045),
                ctl_strong: rgba(15, 23, 42, 0.085),
                hover: rgba(15, 23, 42, 0.045),
                selrow: rgba(37, 99, 235, 0.11),
                glass_bg: rgba(252, 253, 255, 0.88),
                glass_text_primary: rgba(15, 23, 42, 1.0),
                glass_text_secondary: rgba(68, 76, 94, 1.0),
                border: rgba(15, 23, 42, 0.085),
                border_strong: rgba(15, 23, 42, 0.15),
                img_outline: rgba(0, 0, 0, 0.10),
                text_primary: rgba(15, 23, 42, 1.0),
                text_secondary: rgba(68, 76, 94, 1.0),
                text_tertiary: rgba(86, 94, 114, 1.0),
                accent: rgba(37, 99, 235, 1.0),
                accent_fill: rgba(37, 99, 235, 1.0),
                on_accent: rgba(255, 255, 255, 1.0),
                mark_bg: rgba(15, 23, 42, 1.0),
                mark_fg: rgba(255, 255, 255, 1.0),
                star: rgba(180, 123, 8, 1.0),
                destructive: rgba(225, 29, 72, 1.0),
                selection: rgba(37, 99, 235, 1.0),
                tag_clothing: rgba(13, 148, 136, 1.0),
                tag_hair: rgba(79, 70, 229, 1.0),
                cell: rgba(235, 237, 243, 1.0),
                scrim: rgba(10, 12, 20, 0.84),
                on_scrim: rgba(255, 255, 255, 1.0),
                chip_color: rgba(219, 39, 119, 1.0),
                chip_tag: rgba(37, 99, 235, 1.0),
                chip_folder: rgba(180, 110, 4, 1.0),
                chip_shape: rgba(5, 150, 105, 1.0),
                chip_rating: rgba(194, 88, 12, 1.0),
                chip_type: rgba(109, 40, 217, 1.0),
            }
        }
    }

    /// Forced-colors high-contrast fallback: fully opaque, maximum-contrast inverted palette
    /// (black canvas, white ink). All alpha is dropped and every pair clears WCAG AAA.
    #[cfg(test)]
    pub fn high_contrast() -> Self {
        Self {
            dark: true,
            bg: rgba(0, 0, 0, 1.0),
            surface: rgba(10, 10, 10, 1.0),
            surface_elevated: rgba(16, 16, 16, 1.0),
            sidebar: rgba(0, 0, 0, 1.0),
            card: rgba(10, 10, 10, 1.0),
            chip: rgba(18, 18, 18, 1.0),
            ctl: rgba(28, 28, 28, 1.0),
            ctl_strong: rgba(56, 56, 56, 1.0),
            hover: rgba(32, 32, 32, 1.0),
            selrow: rgba(44, 44, 44, 1.0),
            glass_bg: rgba(10, 10, 10, 1.0),
            glass_text_primary: rgba(255, 255, 255, 1.0),
            glass_text_secondary: rgba(230, 230, 230, 1.0),
            border: rgba(255, 255, 255, 1.0),
            border_strong: rgba(255, 255, 255, 1.0),
            img_outline: rgba(255, 255, 255, 1.0),
            text_primary: rgba(255, 255, 255, 1.0),
            text_secondary: rgba(230, 230, 230, 1.0),
            text_tertiary: rgba(205, 205, 205, 1.0),
            accent: rgba(110, 175, 255, 1.0),
            accent_fill: rgba(37, 99, 235, 1.0),
            on_accent: rgba(255, 255, 255, 1.0),
            mark_bg: rgba(255, 255, 255, 1.0),
            mark_fg: rgba(0, 0, 0, 1.0),
            star: rgba(255, 224, 130, 1.0),
            destructive: rgba(255, 130, 150, 1.0),
            selection: rgba(255, 255, 255, 1.0),
            tag_clothing: rgba(120, 230, 210, 1.0),
            tag_hair: rgba(170, 180, 255, 1.0),
            cell: rgba(18, 18, 18, 1.0),
            scrim: rgba(0, 0, 0, 1.0),
            on_scrim: rgba(255, 255, 255, 1.0),
            chip_color: rgba(255, 150, 210, 1.0),
            chip_tag: rgba(140, 190, 255, 1.0),
            chip_folder: rgba(255, 215, 100, 1.0),
            chip_shape: rgba(110, 235, 180, 1.0),
            chip_rating: rgba(255, 175, 100, 1.0),
            chip_type: rgba(195, 175, 255, 1.0),
        }
    }
}

/// Curated Eagle-style 10-hue tag pill colors (`fill`, `border`, `ink`, `dot`), WCAG-AA tuned
/// for both Obsidian Studio (dark) and Museum Alabaster (light).
#[derive(Debug, Clone, Copy)]
pub struct TagPillColors {
    pub fill: Color,
    pub border: Color,
    pub ink: Color,
    pub dot: Color,
}

/// Deterministic FNV-1a hash of a lowercase tag name, used to map uncategorized tags stably to
/// one of the 10 jewel hues across Inspector, Filter Bar, Tag Browser, and Search Autocomplete.
fn fnv1a_lower(s: &str) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for b in s.bytes() {
        h ^= u32::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(16_777_619);
    }
    h
}

/// Resolves a tag name + optional group into one of 10 harmonious semantic hue slots (`0..10`).
pub fn tag_hue_index(name: &str, group: &str) -> usize {
    let lower = name.trim().to_ascii_lowercase();
    let grp = group.trim().to_ascii_lowercase();

    // 1. Explicit warning / content-rating tags -> Crimson (#1)
    if lower.starts_with("rating:")
        || lower == "nsfw"
        || lower == "explicit"
        || lower == "suggestive"
        || grp.contains("rating")
    {
        return 1;
    }
    // 2. AI provenance / technical / counts -> Steel Slate (#9)
    if lower.starts_with("ai:")
        || lower == "1girl"
        || lower == "1boy"
        || lower == "solo"
        || lower == "2girls"
        || lower.starts_with("meta:")
        || grp == "ai"
    {
        return 9;
    }
    // 3. Series / copyright / franchise -> Amber (#2)
    if lower.starts_with("series:")
        || lower.starts_with("copyright:")
        || grp.contains("series")
        || grp.contains("copyright")
    {
        return 2;
    }
    // 4. Character -> Olive Gold (#3)
    if lower.starts_with("character:") || grp.contains("character") {
        return 3;
    }
    // 5. Creator / artist / performer -> Iris Purple (#4)
    if lower.starts_with("creator:")
        || lower.starts_with("artist:")
        || lower.starts_with("cosplayer:")
        || grp.contains("creator")
        || grp.contains("artist")
        || grp.contains("performer")
    {
        return 4;
    }
    // 6. Clothing / apparel -> Teal Cyan (#6)
    if lower.starts_with("clothing:")
        || grp.contains("cloth")
        || grp.contains("outfit")
        || grp.contains("apparel")
        || lower.contains("gloves")
        || lower.contains("swimsuit")
        || lower.contains("thighhigh")
        || lower.contains("dress")
        || lower.contains("skirt")
        || lower.contains("bikini")
        || lower.contains("stocking")
        || lower.contains("lingerie")
        || lower.contains("jacket")
        || lower.contains("shirt")
        || lower.contains("boots")
        || lower.contains("heels")
        || lower.contains("uniform")
    {
        return 6;
    }
    // 7. Hair & eyes -> Indigo (#7)
    if lower.starts_with("hair:")
        || lower.starts_with("eyes:")
        || grp.contains("hair")
        || grp.contains("eyes")
        || lower.ends_with(" hair")
        || lower.ends_with(" eyes")
        || lower.contains("twintails")
        || lower.contains("ponytail")
    {
        return 7;
    }
    // 8. Props / weapons / environment -> Emerald (#8)
    if grp.contains("prop")
        || grp.contains("scene")
        || grp.contains("env")
        || lower.contains("sword")
        || lower.contains("katana")
        || lower.contains("weapon")
        || lower.contains("outdoor")
        || lower.contains("studio")
        || lower.contains("flower")
    {
        return 8;
    }
    // 9. Medium / cosplay / photo -> Cerulean (#0)
    if lower == "cosplay"
        || lower == "photo"
        || lower == "illustration"
        || lower == "portrait"
        || lower == "video"
        || grp.contains("medium")
        || grp.contains("style")
    {
        return 0;
    }
    // 10. Deterministic hash across the 9 non-crimson hues so ordinary tags never look like warnings.
    const ORDINARY: [usize; 9] = [0, 2, 3, 4, 5, 6, 7, 8, 9];
    ORDINARY[(fnv1a_lower(&lower) as usize) % ORDINARY.len()]
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strictly parses 6-digit `#RRGGBB` or `RRGGBB` (ASCII-safe) into `(r, g, b)`.
pub fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let s = hex.trim().trim_start_matches('#').as_bytes();
    if s.len() != 6 {
        return None;
    }
    Some((
        hex_nibble(s[0])? * 16 + hex_nibble(s[1])?,
        hex_nibble(s[2])? * 16 + hex_nibble(s[3])?,
        hex_nibble(s[4])? * 16 + hex_nibble(s[5])?,
    ))
}

/// Parses `#RRGGBB`, `RRGGBB`, `#RGB`, or `RGB` (ASCII-safe) into `(r, g, b)`.
pub fn parse_hex_rgb_shorthand(hex: &str) -> Option<(u8, u8, u8)> {
    let s = hex.trim().trim_start_matches('#').as_bytes();
    match s.len() {
        3 => Some((
            hex_nibble(s[0])? * 17,
            hex_nibble(s[1])? * 17,
            hex_nibble(s[2])? * 17,
        )),
        6 => parse_hex_rgb(hex),
        _ => None,
    }
}

/// Returns Eagle-style color-coded tag pill colors (`fill`, `border`, `ink`, `dot`) for a tag.
/// If a user-configured tag-group `#RRGGBB` color is provided, derives crisp dark/light tokens
/// from it; otherwise uses the curated 10-hue semantic palette.
pub fn tag_pill_palette(
    name: &str,
    group: &str,
    custom_hex: Option<&str>,
    dark: bool,
) -> TagPillColors {
    if let Some((r, g, b)) = custom_hex.and_then(parse_hex_rgb) {
        return if dark {
            let ink_r = r.saturating_add(((255 - r) as f32 * 0.52) as u8);
            let ink_g = g.saturating_add(((255 - g) as f32 * 0.52) as u8);
            let ink_b = b.saturating_add(((255 - b) as f32 * 0.52) as u8);
            TagPillColors {
                fill: rgba(r, g, b, 0.18),
                border: rgba(r, g, b, 0.45),
                ink: rgba(ink_r, ink_g, ink_b, 1.0),
                dot: rgba(r, g, b, 1.0),
            }
        } else {
            let ink_r = (f32::from(r) * 0.68) as u8;
            let ink_g = (f32::from(g) * 0.68) as u8;
            let ink_b = (f32::from(b) * 0.68) as u8;
            TagPillColors {
                fill: rgba(r, g, b, 0.11),
                border: rgba(r, g, b, 0.34),
                ink: rgba(ink_r, ink_g, ink_b, 1.0),
                dot: rgba(r, g, b, 1.0),
            }
        };
    }

    let idx = tag_hue_index(name, group);
    if dark {
        match idx {
            0 => TagPillColors {
                fill: rgba(56, 139, 253, 0.17),
                border: rgba(88, 166, 255, 0.44),
                ink: rgba(186, 220, 255, 1.0),
                dot: rgba(88, 166, 255, 1.0),
            },
            1 => TagPillColors {
                fill: rgba(248, 81, 73, 0.18),
                border: rgba(255, 123, 114, 0.45),
                ink: rgba(255, 193, 189, 1.0),
                dot: rgba(255, 123, 114, 1.0),
            },
            2 => TagPillColors {
                fill: rgba(210, 153, 34, 0.18),
                border: rgba(227, 179, 65, 0.45),
                ink: rgba(253, 224, 147, 1.0),
                dot: rgba(227, 179, 65, 1.0),
            },
            3 => TagPillColors {
                fill: rgba(163, 177, 44, 0.17),
                border: rgba(190, 204, 68, 0.42),
                ink: rgba(233, 242, 157, 1.0),
                dot: rgba(190, 204, 68, 1.0),
            },
            4 => TagPillColors {
                fill: rgba(139, 92, 246, 0.18),
                border: rgba(167, 139, 250, 0.45),
                ink: rgba(221, 214, 254, 1.0),
                dot: rgba(167, 139, 250, 1.0),
            },
            5 => TagPillColors {
                fill: rgba(192, 108, 168, 0.18),
                border: rgba(216, 138, 194, 0.44),
                ink: rgba(248, 208, 236, 1.0),
                dot: rgba(216, 138, 194, 1.0),
            },
            6 => TagPillColors {
                fill: rgba(20, 184, 166, 0.18),
                border: rgba(45, 212, 191, 0.44),
                ink: rgba(178, 245, 234, 1.0),
                dot: rgba(45, 212, 191, 1.0),
            },
            7 => TagPillColors {
                fill: rgba(99, 102, 241, 0.18),
                border: rgba(129, 140, 248, 0.45),
                ink: rgba(199, 210, 254, 1.0),
                dot: rgba(129, 140, 248, 1.0),
            },
            8 => TagPillColors {
                fill: rgba(34, 197, 94, 0.17),
                border: rgba(74, 222, 128, 0.42),
                ink: rgba(187, 247, 208, 1.0),
                dot: rgba(74, 222, 128, 1.0),
            },
            _ => TagPillColors {
                fill: rgba(148, 163, 184, 0.15),
                border: rgba(148, 163, 184, 0.36),
                ink: rgba(226, 232, 240, 1.0),
                dot: rgba(148, 163, 184, 1.0),
            },
        }
    } else {
        match idx {
            0 => TagPillColors {
                fill: rgba(37, 99, 235, 0.11),
                border: rgba(37, 99, 235, 0.32),
                ink: rgba(29, 78, 216, 1.0),
                dot: rgba(37, 99, 235, 1.0),
            },
            1 => TagPillColors {
                fill: rgba(225, 29, 72, 0.11),
                border: rgba(225, 29, 72, 0.32),
                ink: rgba(190, 18, 60, 1.0),
                dot: rgba(225, 29, 72, 1.0),
            },
            2 => TagPillColors {
                fill: rgba(217, 119, 6, 0.12),
                border: rgba(217, 119, 6, 0.34),
                ink: rgba(146, 64, 14, 1.0),
                dot: rgba(217, 119, 6, 1.0),
            },
            3 => TagPillColors {
                fill: rgba(101, 163, 13, 0.12),
                border: rgba(101, 163, 13, 0.34),
                ink: rgba(63, 98, 18, 1.0),
                dot: rgba(101, 163, 13, 1.0),
            },
            4 => TagPillColors {
                fill: rgba(124, 58, 237, 0.11),
                border: rgba(124, 58, 237, 0.32),
                ink: rgba(91, 33, 182, 1.0),
                dot: rgba(124, 58, 237, 1.0),
            },
            5 => TagPillColors {
                fill: rgba(192, 38, 211, 0.10),
                border: rgba(192, 38, 211, 0.30),
                ink: rgba(134, 25, 143, 1.0),
                dot: rgba(192, 38, 211, 1.0),
            },
            6 => TagPillColors {
                fill: rgba(13, 148, 136, 0.11),
                border: rgba(13, 148, 136, 0.32),
                ink: rgba(15, 118, 110, 1.0),
                dot: rgba(13, 148, 136, 1.0),
            },
            7 => TagPillColors {
                fill: rgba(79, 70, 229, 0.11),
                border: rgba(79, 70, 229, 0.32),
                ink: rgba(55, 48, 163, 1.0),
                dot: rgba(79, 70, 229, 1.0),
            },
            8 => TagPillColors {
                fill: rgba(22, 163, 74, 0.11),
                border: rgba(22, 163, 74, 0.32),
                ink: rgba(21, 128, 61, 1.0),
                dot: rgba(22, 163, 74, 1.0),
            },
            _ => TagPillColors {
                fill: rgba(71, 85, 105, 0.10),
                border: rgba(71, 85, 105, 0.28),
                ink: rgba(51, 65, 85, 1.0),
                dot: rgba(71, 85, 105, 1.0),
            },
        }
    }
}

/// Exact IEC 61966-2-1 sRGB byte (`0..=255`) → linear light (`0.0..=1.0`) lookup table so
/// [`rgba`] remains a zero-cost `const fn`.
#[allow(clippy::excessive_precision)]
const SRGB_TO_LINEAR: [f32; 256] = [
    0.00000000, 0.00030353, 0.00060705, 0.00091058, 0.00121411, 0.00151763, 0.00182116, 0.00212469,
    0.00242822, 0.00273174, 0.00303527, 0.00334654, 0.00367651, 0.00402472, 0.00439144, 0.00477695,
    0.00518152, 0.00560539, 0.00604883, 0.00651209, 0.00699541, 0.00749903, 0.00802319, 0.00856813,
    0.00913406, 0.00972122, 0.01032982, 0.01096009, 0.01161225, 0.01228649, 0.01298303, 0.01370208,
    0.01444384, 0.01520851, 0.01599629, 0.01680738, 0.01764195, 0.01850022, 0.01938236, 0.02028856,
    0.02121901, 0.02217388, 0.02315337, 0.02415763, 0.02518686, 0.02624122, 0.02732089, 0.02842604,
    0.02955683, 0.03071344, 0.03189603, 0.03310477, 0.03433981, 0.03560131, 0.03688945, 0.03820437,
    0.03954624, 0.04091520, 0.04231141, 0.04373503, 0.04518620, 0.04666509, 0.04817182, 0.04970657,
    0.05126946, 0.05286065, 0.05448028, 0.05612849, 0.05780543, 0.05951124, 0.06124605, 0.06301002,
    0.06480327, 0.06662594, 0.06847817, 0.07036010, 0.07227185, 0.07421357, 0.07618538, 0.07818742,
    0.08021982, 0.08228271, 0.08437621, 0.08650046, 0.08865559, 0.09084171, 0.09305896, 0.09530747,
    0.09758735, 0.09989873, 0.10224173, 0.10461648, 0.10702310, 0.10946171, 0.11193243, 0.11443537,
    0.11697067, 0.11953843, 0.12213877, 0.12477182, 0.12743768, 0.13013648, 0.13286832, 0.13563333,
    0.13843162, 0.14126329, 0.14412847, 0.14702727, 0.14995979, 0.15292615, 0.15592646, 0.15896084,
    0.16202938, 0.16513219, 0.16826940, 0.17144110, 0.17464740, 0.17788842, 0.18116424, 0.18447499,
    0.18782077, 0.19120168, 0.19461783, 0.19806932, 0.20155625, 0.20507874, 0.20863687, 0.21223076,
    0.21586050, 0.21952620, 0.22322796, 0.22696587, 0.23074005, 0.23455058, 0.23839757, 0.24228112,
    0.24620133, 0.25015828, 0.25415209, 0.25818285, 0.26225066, 0.26635560, 0.27049779, 0.27467731,
    0.27889426, 0.28314874, 0.28744084, 0.29177065, 0.29613827, 0.30054379, 0.30498731, 0.30946892,
    0.31398871, 0.31854678, 0.32314321, 0.32777810, 0.33245154, 0.33716362, 0.34191442, 0.34670406,
    0.35153260, 0.35640014, 0.36130678, 0.36625260, 0.37123768, 0.37626212, 0.38132601, 0.38642943,
    0.39157248, 0.39675523, 0.40197778, 0.40724021, 0.41254261, 0.41788507, 0.42326767, 0.42869050,
    0.43415364, 0.43965717, 0.44520119, 0.45078578, 0.45641102, 0.46207700, 0.46778380, 0.47353150,
    0.47932018, 0.48514994, 0.49102085, 0.49693300, 0.50288646, 0.50888132, 0.51491767, 0.52099557,
    0.52711513, 0.53327640, 0.53947949, 0.54572446, 0.55201140, 0.55834039, 0.56471151, 0.57112483,
    0.57758044, 0.58407842, 0.59061884, 0.59720179, 0.60382734, 0.61049557, 0.61720656, 0.62396039,
    0.63075714, 0.63759687, 0.64447968, 0.65140564, 0.65837482, 0.66538730, 0.67244316, 0.67954247,
    0.68668531, 0.69387176, 0.70110189, 0.70837578, 0.71569350, 0.72305513, 0.73046074, 0.73791041,
    0.74540421, 0.75294222, 0.76052450, 0.76815115, 0.77582222, 0.78353779, 0.79129794, 0.79910274,
    0.80695226, 0.81484657, 0.82278575, 0.83076988, 0.83879901, 0.84687323, 0.85499261, 0.86315721,
    0.87136712, 0.87962240, 0.88792312, 0.89626935, 0.90466117, 0.91309865, 0.92158186, 0.93011086,
    0.93868573, 0.94730654, 0.95597335, 0.96468625, 0.97344529, 0.98225055, 0.99110210, 1.00000000,
];

/// Converts CSS sRGB bytes (`r`, `g`, `b`) + straight alpha (`a`) into a linear-light [`Color`]
/// matching Rune's rendering pipeline.
pub const fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color {
        r: SRGB_TO_LINEAR[r as usize],
        g: SRGB_TO_LINEAR[g as usize],
        b: SRGB_TO_LINEAR[b as usize],
        a,
    }
}

/// Alpha-composites `fg` over `bg` in linear light (premultiplied source-over), matching Rune's
/// GPU compositor. Returns straight (unpremultiplied) alpha.
pub fn composite_over(fg: Color, bg: Color) -> Color {
    let k = bg.a * (1.0 - fg.a);
    let a = fg.a + k;
    if a <= 0.0 {
        Color::TRANSPARENT
    } else {
        Color {
            r: (fg.r * fg.a + bg.r * k) / a,
            g: (fg.g * fg.a + bg.g * k) / a,
            b: (fg.b * fg.a + bg.b * k) / a,
            a,
        }
    }
}

/// WCAG 2.1 contrast ratio between two opaque linear-light [`Color`]s: `(L1 + 0.05) / (L2 + 0.05)`.
/// Composite any translucency with [`composite_over`] first.
pub fn contrast_ratio(fg: Color, bg: Color) -> f32 {
    let l1 = fg.luminance();
    let l2 = bg.luminance();
    (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: Color = Color::WHITE;
    const BLACK: Color = Color::BLACK;

    fn assert_aa(ratio: f32, what: &str) {
        assert!(
            ratio >= 4.5,
            "{what}: contrast {ratio:.2}:1 is below WCAG AA (4.5:1)"
        );
    }

    fn surface_pairs(t: &PhoenixTheme) -> [(&'static str, Color, Color); 12] {
        [
            ("primary on canvas", t.text_primary, t.bg),
            ("primary on panel", t.text_primary, t.surface),
            ("primary on sidebar", t.text_primary, t.sidebar),
            ("primary on card", t.text_primary, t.card),
            ("primary on elevated", t.text_primary, t.surface_elevated),
            ("secondary on canvas", t.text_secondary, t.bg),
            ("secondary on panel", t.text_secondary, t.surface),
            ("secondary on sidebar", t.text_secondary, t.sidebar),
            ("secondary on card", t.text_secondary, t.card),
            (
                "secondary on elevated",
                t.text_secondary,
                t.surface_elevated,
            ),
            ("tertiary on panel", t.text_tertiary, t.surface),
            ("tertiary on card", t.text_tertiary, t.card),
        ]
    }

    #[test]
    fn dark_tokens_round_trip_to_exact_css_hex() {
        let dark = PhoenixTheme::for_mode(true);
        assert_eq!(dark.bg.hex(), "#06070aff");
        assert_eq!(dark.surface.hex(), "#10131bff");
        assert_eq!(dark.sidebar.hex(), "#0b0d13ff");
        assert_eq!(dark.card.hex(), "#161a24ff");
        assert_eq!(dark.accent.hex(), "#5b9bffff");
        assert_eq!(dark.accent_fill.hex(), "#2563ebff");
    }

    #[test]
    fn studio_presets_match_the_settings_swatches_and_readable_labels() {
        use crate::state::{DesktopState, ThemePreset};
        let mut state = DesktopState::default();
        for preset in [
            ThemePreset::ObsidianStudio,
            ThemePreset::OledMidnight,
            ThemePreset::MuseumAlabaster,
        ] {
            state.dark = preset.is_dark();
            state.prefs.theme_preset = preset;
            let theme = PhoenixTheme::from_state(&state);
            let (bg, surface, accent) = preset.preview_hex();
            for (hex, color) in [
                (bg, theme.bg),
                (surface, theme.surface),
                (accent, theme.accent),
            ] {
                assert_eq!(PhoenixTheme::parse_hex_color(hex), Some(color));
            }
            for (what, fg, bg) in surface_pairs(&theme) {
                assert_aa(contrast_ratio(fg, bg), &format!("{preset:?} {what}"));
            }
            let control = composite_over(theme.ctl, theme.surface);
            for bg in [theme.surface, theme.sidebar, control] {
                assert_aa(contrast_ratio(theme.accent, bg), "accent text");
            }
            let selected = composite_over(theme.selrow, theme.sidebar);
            assert_aa(
                contrast_ratio(theme.accent_ink(selected), selected),
                "selected count",
            );
        }
    }

    #[test]
    fn desktop_text_pairs_clear_aa_on_their_actual_surfaces() {
        use crate::state::{DesktopState, ThemePreset};
        let mut state = DesktopState::default();
        for (&preset, dark) in ThemePreset::ALL
            .iter()
            .flat_map(|preset| [false, true].map(|dark| (preset, dark)))
        {
            state.dark = dark;
            state.prefs.theme_preset = preset;
            let t = PhoenixTheme::from_state(&state);
            for bg in [
                t.surface,
                composite_over(t.hover, t.surface),
                composite_over(t.selrow, t.surface),
            ] {
                assert!(
                    contrast_ratio(t.list_indicator(), bg) >= 3.0,
                    "{preset:?} dark={dark} selection"
                );
            }
            let check = |label, ink, bg| {
                assert_aa(
                    contrast_ratio(ink, bg),
                    &format!(
                        "{preset:?} {label} {} on {}",
                        Color::hex(ink),
                        Color::hex(bg)
                    ),
                )
            };
            for surface in [
                t.surface,
                t.bg,
                t.sidebar,
                t.card,
                t.chip,
                t.surface_elevated,
            ] {
                for ink in [
                    t.text_primary,
                    t.text_secondary,
                    t.text_tertiary,
                    t.accent_ink(surface),
                ] {
                    check("base", ink, surface);
                }
            }
            for surface in [t.sidebar, t.surface, t.card, t.surface_elevated] {
                for layer in [t.ctl, t.ctl_strong, t.hover, t.selrow, t.menu_surface()] {
                    let bg = composite_over(layer, surface);
                    for ink in [
                        t.text_primary,
                        t.text_secondary,
                        t.text_tertiary,
                        t.accent_ink(bg),
                    ] {
                        check("control", ink, bg);
                    }
                }
                for opacity in [0.09, 0.11, 0.15, 0.16, 0.18] {
                    let bg = composite_over(t.accent.alpha(opacity), surface);
                    check("selection", t.accent_ink(bg), bg);
                    check("selection", t.text_primary, bg);
                }
                for (name, group) in [
                    ("rating:x", ""),
                    ("series:x", ""),
                    ("character:x", ""),
                    ("ai:x", ""),
                    ("photo", ""),
                    ("creator:x", ""),
                    ("prop", "Props"),
                    ("hair:x", ""),
                    ("clothing:x", ""),
                    ("other", ""),
                ] {
                    let pal = t.info_tag(name, group);
                    check("tag", pal.ink, composite_over(pal.fill, surface));
                }
            }
            for photo in [WHITE, BLACK] {
                let glass = composite_over(t.glass_bg, photo);
                check("glass", t.glass_text_primary, glass);
                check("glass", t.glass_text_secondary, glass);
                check("media badge", t.on_scrim, composite_over(t.scrim, photo));
            }
            let room = t.viewer();
            let brightest = PhoenixTheme { accent: WHITE, ..t }.viewer();
            for photo in [WHITE, BLACK] {
                let glass = composite_over(room.glass_bg, photo);
                check("viewer glass", room.glass_text_primary, glass);
                check("viewer glass", room.glass_text_secondary, glass);
                let menu = composite_over(room.menu_surface(), photo);
                for layer in [room.selrow, room.hover, brightest.selrow] {
                    let bg = composite_over(layer, menu);
                    check("tool label", room.glass_text_primary, bg);
                    check("tool shortcut", room.glass_text_secondary, bg);
                }
            }
            for theme in [t, room] {
                check(
                    "crop, slideshow, assistant, file action",
                    theme.on_accent,
                    theme.accent_fill,
                );
                check("active hover", theme.on_accent, theme.action_hover());
            }
        }
    }

    #[test]
    fn opposite_modes_preserve_the_selected_family_and_custom_viewer_accent() {
        use crate::state::{DesktopState, ThemePreset};
        let mut state = DesktopState::default();
        for &preset in ThemePreset::ALL {
            for dark in [false, true] {
                state.dark = dark;
                state.prefs.theme_preset = preset;
                assert_eq!(preset.in_mode(dark).is_dark(), dark);
                state.prefs.accent_hex.clear();
                let t = PhoenixTheme::from_state(&state);
                if matches!(preset, ThemePreset::WarmPaper | ThemePreset::WarmDarkroom) {
                    assert_eq!(
                        t.accent,
                        PhoenixTheme::parse_hex_color(if dark { "#f59e0b" } else { "#d97706" })
                            .unwrap()
                    );
                }
                state.prefs.accent_hex = "#91dede".into();
                let room = PhoenixTheme::from_state(&state).viewer();
                assert_eq!(room.accent, rgba(145, 222, 222, 1.0));
                assert_eq!(room.selection, room.accent);
                assert_aa(
                    contrast_ratio(room.on_accent, room.accent_fill),
                    "viewer action",
                );
                assert_aa(
                    contrast_ratio(room.on_accent, room.action_hover()),
                    "viewer hover",
                );
            }
        }
    }

    #[test]
    fn desktop_primary_actions_keep_white_text_legible_for_every_accent() {
        use crate::state::{DesktopState, ThemePreset};
        let mut state = DesktopState::default();
        for &preset in ThemePreset::ALL {
            state.dark = preset.is_dark();
            state.prefs.theme_preset = preset;
            for accent in ["", "#ffffff", "#ffff00", "#00FF80", "#001133"] {
                state.prefs.accent_hex = accent.to_owned();
                let t = PhoenixTheme::from_state(&state);
                assert_aa(
                    contrast_ratio(t.on_accent, t.accent_fill),
                    &format!("{preset:?} {accent} filled control"),
                );
                if let Some(chosen) = PhoenixTheme::parse_hex_color(accent) {
                    assert_eq!(t.accent, chosen);
                }
            }
        }
    }

    #[test]
    fn light_surface_text_meets_aa() {
        let t = PhoenixTheme::for_mode(false);
        for (what, fg, bg) in surface_pairs(&t) {
            assert_aa(contrast_ratio(fg, bg), &format!("light {what}"));
        }
    }

    #[test]
    fn control_and_selection_surfaces_meet_aa() {
        for (mode, t) in [
            ("light", PhoenixTheme::for_mode(false)),
            ("dark", PhoenixTheme::for_mode(true)),
        ] {
            for (base_name, base) in [
                ("sidebar", t.sidebar),
                ("elevated", t.surface_elevated),
                ("surface", t.surface),
            ] {
                let ctl = composite_over(t.ctl, base);
                let sel = composite_over(t.selrow, base);
                assert_aa(
                    contrast_ratio(t.text_tertiary, ctl),
                    &format!("{mode} tertiary on ctl over {base_name}"),
                );
                assert_aa(
                    contrast_ratio(t.text_tertiary, sel),
                    &format!("{mode} tertiary on selrow over {base_name}"),
                );
                assert_aa(
                    contrast_ratio(t.text_secondary, sel),
                    &format!("{mode} secondary on selrow over {base_name}"),
                );
            }
        }
    }

    #[test]
    fn dark_surface_text_meets_aa() {
        let t = PhoenixTheme::for_mode(true);
        for (what, fg, bg) in surface_pairs(&t) {
            assert_aa(contrast_ratio(fg, bg), &format!("dark {what}"));
        }
    }

    #[test]
    fn glass_text_meets_aa_over_pure_thumbnails() {
        for (mode, t) in [
            ("light", PhoenixTheme::for_mode(false)),
            ("dark", PhoenixTheme::for_mode(true)),
        ] {
            for (thumb, bg) in [("white", WHITE), ("black", BLACK)] {
                let capsule = composite_over(t.glass_bg, bg);
                let primary = contrast_ratio(t.glass_text_primary, capsule);
                let secondary = contrast_ratio(t.glass_text_secondary, capsule);

                assert_aa(
                    primary,
                    &format!("{mode} glass primary over {thumb} thumbnail"),
                );
                assert_aa(
                    secondary,
                    &format!("{mode} glass secondary over {thumb} thumbnail"),
                );
            }
        }
    }

    #[test]
    fn high_contrast_text_meets_aa() {
        let t = PhoenixTheme::high_contrast();
        for (what, fg, bg) in surface_pairs(&t) {
            assert_aa(contrast_ratio(fg, bg), &format!("high-contrast {what}"));
        }
        for (thumb, bg) in [("white", WHITE), ("black", BLACK)] {
            let capsule = composite_over(t.glass_bg, bg);
            assert_aa(
                contrast_ratio(t.glass_text_primary, capsule),
                &format!("high-contrast glass primary over {thumb} thumbnail"),
            );
            assert_aa(
                contrast_ratio(t.glass_text_secondary, capsule),
                &format!("high-contrast glass secondary over {thumb} thumbnail"),
            );
        }
    }

    #[test]
    fn contrast_known_wcag_values() {
        let ratio = contrast_ratio(WHITE, BLACK);
        assert!((ratio - 21.0).abs() < 0.2, "white/black ratio {ratio:.2}");

        let grey7676 = rgba(118, 118, 118, 1.0);
        let ratio = contrast_ratio(grey7676, WHITE);
        assert!(
            (ratio - 4.54).abs() < 0.06,
            "grey on white ratio {ratio:.2}"
        );
    }

    #[test]
    fn composite_over_is_source_over() {
        let half_white = rgba(255, 255, 255, 0.5);
        let over_black = composite_over(half_white, BLACK);
        assert_eq!(over_black.r, 0.5);
        assert_eq!(over_black.a, 1.0);

        let over_white = composite_over(half_white, WHITE);
        assert_eq!(over_white.r, 1.0);

        let transparent_black = rgba(0, 0, 0, 0.0);
        let layered = composite_over(half_white, transparent_black);
        assert_eq!(layered.r, 1.0);
        assert_eq!(layered.a, 0.5);
        let final_rgb = composite_over(layered, BLACK);
        assert!(
            (final_rgb.r - 0.5).abs() < 1e-6,
            "layered rgb {}",
            final_rgb.r
        );
        assert_eq!(final_rgb.a, 1.0);
    }

    #[test]
    fn parse_hex_rgb_handles_valid_shorthand_and_non_ascii_without_panicking() {
        assert_eq!(parse_hex_rgb("#ff8000"), Some((255, 128, 0)));
        assert_eq!(parse_hex_rgb("  FF8000  "), Some((255, 128, 0)));
        // Strict 6-digit parser rejects 3-digit shorthand so settings inputs do not save
        // prematurely while typing a 6-digit hex code like `#1a1c22`.
        assert_eq!(parse_hex_rgb("#1a1"), None);
        assert_eq!(PhoenixTheme::parse_hex_color("#1a1"), None);
        assert_eq!(PhoenixTheme::parse_hex_color("f80"), None);
        assert!(PhoenixTheme::parse_hex_color("#1a1c22").is_some());

        // Shorthand-capable parser supports both #RGB and #RRGGBB.
        assert_eq!(parse_hex_rgb_shorthand("#ff8000"), Some((255, 128, 0)));
        assert_eq!(parse_hex_rgb_shorthand("#f80"), Some((255, 136, 0)));
        assert_eq!(parse_hex_rgb_shorthand("0aF"), Some((0, 170, 255)));

        // 6-byte and 3-byte non-ASCII UTF-8 strings must return None without slicing on a
        // non-char boundary and panicking.
        assert_eq!("ééé".len(), 6);
        assert_eq!(parse_hex_rgb("ééé"), None);
        assert_eq!(parse_hex_rgb("#ééé"), None);
        assert_eq!(parse_hex_rgb_shorthand("ééé"), None);
        assert_eq!("🦀ab".len(), 6);
        assert_eq!(parse_hex_rgb("🦀ab"), None);
        assert_eq!("あ".len(), 3);
        assert_eq!(parse_hex_rgb("あ"), None);
        assert_eq!(parse_hex_rgb_shorthand("あ"), None);
        assert_eq!(parse_hex_rgb_shorthand("#あ"), None);
        assert_eq!(parse_hex_rgb("日本語"), None);

        assert_eq!(parse_hex_rgb(""), None);
        assert_eq!(parse_hex_rgb("#12"), None);
        assert_eq!(parse_hex_rgb("#12345"), None);
        assert_eq!(parse_hex_rgb("#1234567"), None);
        assert_eq!(parse_hex_rgb("#gggggg"), None);
    }
}
