// A popover menu that springs smoothly from the control that opened it: one solid card, flat rows (no glass inside glass),
// checkmarks on active items, subtle row dividers, and haptic press feedback.

import { ScrollView, ScrollViewContent, View } from "nitro-ui-renderer";
import { useTextSize } from "../accessibility.ts";
import { useT } from "../../i18n/index.ts";
import { SvgIcon } from "../icons.tsx";
import { GlassSheetCard, Label, Tap, css, darkroomPalette, useTheme } from "../kit.tsx";
import { AnimatedPresence } from "../motion.tsx";
import { triggerHaptic } from "../nativeBridge.ts";
import type { ChromeMenuEntry } from "./ChromeContext.tsx";
import type { Ink } from "./ChromeGlass.tsx";
import type { Rect } from "./geometry.ts";

export const MENU_ROW = 44;
export const MENU_W = 240;
const MENU_PAD = 6;
const MENU_MARGIN = 12;

export interface MenuAnchor {
  /** Which edge of the content rect the menu hangs from. */
  readonly side: "left" | "right";
  /** Distance from that edge to the menu card. */
  readonly inset: number;
  /** Y of the trigger button; the card top aligns here, or its bottom when `align` is "bottom". */
  readonly y: number;
  readonly align: "top" | "bottom";
}

export interface ChromeMenuProps {
  readonly show: boolean;
  readonly entries: readonly ChromeMenuEntry[];
  readonly anchor: MenuAnchor;
  /** AppFrame's `layout.rect` for card placement within the content pane. */
  readonly bounds: Rect;
  /** Full window dimensions so the dimming scrim covers the entire screen including rail and sidebar. */
  readonly windowWidth?: number;
  readonly windowHeight?: number;
  readonly ink: Ink;
  readonly onClose: () => void;
}

export function menuCardHeight(count: number, windowHeight: number, row: number = MENU_ROW): number {
  const separators = Math.max(0, count - 1);
  return Math.min(count * row + separators + MENU_PAD * 2, Math.max(row + MENU_PAD * 2, windowHeight - MENU_MARGIN * 2));
}

export function ChromeMenu({ show, entries, anchor, bounds, windowWidth, windowHeight, ink, onClose }: ChromeMenuProps) {
  const t = useT();
  const { palette } = useTheme();
  // Labels are one line, so the card grows with the text size instead of truncating them.
  const scale = useTextSize(15, true) / 15;
  const row = Math.max(44, Math.round(MENU_ROW * Math.min(scale, 1.3)));
  const height = menuCardHeight(entries.length, bounds.h, row);
  const width = Math.min(Math.round(MENU_W * scale), Math.max(0, bounds.w - MENU_MARGIN * 2));
  const dangerInk = ink.dark ? darkroomPalette.danger : palette.danger;
  const entryInk = (entry: ChromeMenuEntry) => (entry.destructive === true ? dangerInk : entry.active === true ? palette.accent : ink.ink);
  const hasIcons = entries.some((entry) => entry.icon !== undefined);
  const anchorY = anchor.y - bounds.y;
  const wanted = anchor.align === "bottom" ? anchorY - height : anchorY;
  const top = bounds.y + Math.max(MENU_MARGIN, Math.min(wanted, bounds.h - height - MENU_MARGIN));
  const left = anchor.side === "right" ? bounds.x + bounds.w - MENU_MARGIN - width : bounds.x + MENU_MARGIN;
  const screenW = windowWidth ?? bounds.x + bounds.w;
  const screenH = windowHeight ?? bounds.y + bounds.h;
  return (
    <AnimatedPresence
      show={show}
      modal
      from="fade"
      preset="snap"
      exitMs={120}
      layout={{ position: "absolute", left: 0, top: 0, width: screenW, height: screenH }}
    >
      <Tap label={t("chrome.dismiss_menu")} onTap={onClose} layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0 }} style={{ background: "rgba(0, 0, 0, 0.16)" }}>
        <View />
      </Tap>
      <AnimatedPresence
        show={show}
        from={anchor.align === "bottom" ? "scaleFromBottom" : anchor.side === "right" ? "scaleFromRight" : "scaleFromTop"}
        preset="snap"
        exitMs={115}
        layout={{ position: "absolute", top, left, width }}
      >
        <GlassSheetCard dark={ink.dark} layout={{ height }}>
          <ScrollView layout={{ flex: 1 }} style={{ cornerRadius: 10 }}>
            <ScrollViewContent layout={{ padding: MENU_PAD }}>
              {entries.map((entry, idx) => (
                <View key={idx}>
                  {idx > 0 ? (
                    <View layout={{ height: 1, marginHorizontal: 12 }} style={{ background: css(ink.dark ? { r: 255, g: 255, b: 255, a: 0.1 } : palette.hair) }} />
                  ) : null}
                  <Tap
                    label={entry.label}
                    selected={entry.active}
                    disabled={entry.disabled}
                    onTap={() => {
                      void triggerHaptic("selection");
                      onClose();
                      entry.onPress();
                    }}
                    layout={{ height: row, paddingHorizontal: 12, flexDirection: "row", alignItems: "center" }}
                    style={{ opacity: entry.disabled === true ? 0.42 : 1 }}
                  >
                    {entry.icon === undefined ? (hasIcons ? <View layout={{ width: 34 }} /> : null) : (
                      <View layout={{ width: 22, marginRight: 12, alignItems: "center" }}>
                        <SvgIcon name={entry.icon} color={entryInk(entry)} size={21} />
                      </View>
                    )}
                    <View layout={{ flex: 1, marginRight: 6 }}>
                      <Label role="body" weight={entry.active === true ? 600 : 400} oneLine color={entryInk(entry)}>
                        {entry.label}
                      </Label>
                    </View>
                    {entry.active === true ? (
                      <SvgIcon name="check" color={palette.accent} size={16} />
                    ) : null}
                  </Tap>
                </View>
              ))}
            </ScrollViewContent>
          </ScrollView>
        </GlassSheetCard>
      </AnimatedPresence>
    </AnimatedPresence>
  );
}
