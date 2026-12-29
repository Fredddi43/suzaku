import { useWorkspaceDispatch } from "./ChromeContext.tsx";
import { useTextSize } from "../accessibility.ts";
// Horizontal-mode top bar (standard iPhone, open portrait): Back droplet, title, action capsule.
// It sits below the status area (insets.top) and never overlaps it. Grid content scrolls under it
// with `scrollInsets.top` padding. Long-pressing icon-only controls pops up a Liquid Glass label.

import { ViewerTitle } from "../screens/ViewerTitle.tsx";
import { darkTopBarLayout } from "../screens/viewerLayout.ts";
import { Menu } from "../screens/ToolSheet.tsx";
import { supportsMenus } from "../nativeBridge.ts";
import { View } from "nitro-ui-renderer";
import { GlassCluster, Label, Tap, useTheme, css } from "../kit.tsx";
import { useT } from "../../i18n/index.ts";
import { SvgIcon, type IconName } from "../icons.tsx";
import { AnimatedPresence, CrossFade } from "../motion.tsx";
import type { ChromeAction, ChromeMenuEntry, ScreenChrome } from "./ChromeContext.tsx";
import { ChromeButton, GlassIconDroplet, GlassSurface, useInk, type ChromeCalloutState } from "./ChromeGlass.tsx";
import type { MenuAnchor } from "./ChromeMenu.tsx";
import { foldedEntries } from "./Rail.tsx";
import { RAIL_BUTTON, RAIL_CAPSULE_PAD, TOP_BAR_H } from "./geometry.ts";

/** Most buttons the top bar's capsule shows before the rest fold into More. */
export const TOP_BAR_MAX_ACTIONS = 4;

export interface TopBarProps {
  readonly chrome: ScreenChrome;
  readonly x: number;
  readonly width: number;
  readonly top: number;
  readonly showTitle: boolean;
  readonly showToggle: boolean;
  readonly onBack: () => void;
  readonly onToggleSidebar: () => void;
  readonly onMenu: (entries: readonly ChromeMenuEntry[], anchor: MenuAnchor, id?: string) => void;
  readonly onCallout?: (callout: ChromeCalloutState | null) => void;
  readonly windowWidth: number;
  readonly menuTop?: number;
  readonly menuRightInset?: number;
}

export function TopBar({
  chrome,
  x,
  width,
  top,
  showTitle,
  showToggle,
  onBack,
  onToggleSidebar,
  onMenu,
  onCallout,
  windowWidth,
  menuTop,
  menuRightInset,
}: TopBarProps) {
  const t = useT();
  const ink = useInk(chrome.tone === "dark");
  const { palette } = useTheme();
  // When a screen places its inline actions in a bottom thumb-zone dock (`topBarMoreOnly`),
  // keep TopBar whisper-clean with only its `more` overflow menu.
  const actions = chrome.topBarMoreOnly === true ? chrome.actions.filter((action) => action.id === "more") : chrome.actions;
  // Reserve the title's space before folding actions into More on narrow phones.
  const leading = (showToggle ? 52 : 0) + (chrome.back ? 44 : 0);
  const darkLayout =
    chrome.tone === "dark"
      ? darkTopBarLayout({
          width,
          leading,
          actionCount: actions.length,
          maxActions: TOP_BAR_MAX_ACTIONS,
          hasBack: chrome.back === true,
        })
      : null;
  const budget = darkLayout ? darkLayout.budget : TOP_BAR_MAX_ACTIONS;
  const inline = actions.length > budget ? actions.slice(0, budget - 1) : actions;
  const folded = actions.slice(inline.length);
  const count = inline.length + (folded.length > 0 ? 1 : 0);
  // Center detail titles in the viewport when there is room for equal side gutters.
  const trailing = count ? count * RAIL_BUTTON + 2 * RAIL_CAPSULE_PAD : 0;
  const balance = darkLayout
    ? darkLayout.balance
    : chrome.back && width - Math.max(leading, trailing) * 2 >= 112
      ? trailing - leading
      : 0;
  const titleWidth = darkLayout
    ? darkLayout.titleWidth
    : width - 32 - leading - trailing - Math.abs(balance) - (chrome.back ? 16 : 8);
  const topIconSize = chrome.tone === "dark" ? 24 : 21;
  const nativeMenu = (action: ChromeAction, entries: readonly ChromeMenuEntry[]) => {
    const used = new Set<string>();
    const keyed = entries.map((entry) => {
      let choice = entry.label;
      if (used.has(choice)) {
        let suffix = 2;
        while (used.has(`${entry.label} (${suffix})`)) suffix++;
        choice = `${entry.label} (${suffix})`;
      }
      used.add(choice);
      return { choice, entry };
    });
    const byChoice = new Map(keyed.map((item) => [item.choice, item.entry]));
    const selectedItem =
      keyed.find((item) => item.entry.active && item.entry.icon === "loop") ??
      keyed.find((item) => item.entry.active);
    const destructiveItem = keyed.find((item) => item.entry.destructive);
    return (
      <Menu
        key={action.id}
        title={action.label}
        choices={keyed.map((item) => item.choice)}
        disabled={keyed.filter((item) => item.entry.disabled).map((item) => item.choice)}
        selected={selectedItem?.choice}
        destructive={destructiveItem?.choice}
        onPick={(choice) => {
          const picked = byChoice.get(choice);
          if (picked && !picked.disabled) picked.onPress();
        }}
        layout={{ width: RAIL_BUTTON, height: RAIL_BUTTON, alignItems: "center", justifyContent: "center" }}
      >
        <SvgIcon name={action.icon} color={action.tint ?? ink.ink} size={topIconSize} />
      </Menu>
    );
  };
  const calloutTop = menuTop ?? top + TOP_BAR_H + 6;
  const holdCallout = (label: string, icon: IconName) =>
    onCallout === undefined
      ? undefined
      : (holding: boolean) =>
          onCallout(holding ? { label, icon, side: "top", inset: calloutTop, anchor: x + width / 2 } : null);
  const menuBelow = (entries: readonly ChromeMenuEntry[], id?: string) =>
    onMenu(entries, {
      side: "right",
      inset: menuRightInset ?? Math.max(8, windowWidth - (x + width)) + 8,
      y: calloutTop,
      align: "top",
    }, id);
  return (
    <View layout={{ position: "absolute", top, left: x, width, height: TOP_BAR_H }}>
      <GlassCluster spacing={8} layout={{ flex: 1, flexDirection: "row", alignItems: "center", paddingHorizontal: 16 }}>
        {showToggle ? (
          <View layout={{ marginRight: 8 }}>
            <GlassIconDroplet
              icon="sidebar"
              iconSize={topIconSize}
              ink={ink}
              diameter={44}
              onPress={onToggleSidebar}
              onHoldChange={holdCallout(t("chrome.show_sidebar"), "sidebar")}
            />
          </View>
        ) : null}
        <AnimatedPresence show={chrome.back === true} from="scaleFromLeft" preset="snap" animateOnMount={false} exitMs={135}>
          <GlassIconDroplet
            icon="chevron-left"
            iconSize={topIconSize}
            ink={ink}
            diameter={44}
            onPress={onBack}
            onHoldChange={holdCallout(t("chrome.back"), "chevron-left")}
          />
        </AnimatedPresence>
        <View
          layout={{
            flex: 1,
            marginLeft: Math.max(0, balance),
            marginRight: Math.max(0, -balance),
            paddingHorizontal: chrome.back ? 8 : 4,
            alignItems: chrome.tone === "dark" ? "center" : "stretch",
            justifyContent: "center",
          }}
        >
          {chrome.tone === "dark" && (chrome.subtitle || (showTitle && chrome.title !== undefined)) ? (
            <ViewerTitle
              name={chrome.title ?? ""}
              ordinal={chrome.subtitle}
              maxWidth={Math.min(280, Math.max(80, titleWidth))}
              compact
              strip={chrome.filmstripVisible}
              onToggle={chrome.onTitlePress}
            />
          ) : chrome.subtitle && chrome.onTitlePress ? (
            <Tap
              label={[
                chrome.title ?? "",
                chrome.subtitle,
                t(chrome.filmstripVisible ? "chrome.hide_filmstrip" : "chrome.show_filmstrip"),
              ].join(", ")}
              onTap={chrome.onTitlePress}
              layout={{ height: 48, justifyContent: "center", alignItems: "center" }}
            >
              <Label role="body" weight={600} oneLine align="center" color={palette.onScrim}>
                {chrome.title ?? ""}
              </Label>
              <View layout={{ flexDirection: "row", alignItems: "center", gap: 5 }}>
                <Label role="meta" oneLine align="center" color={palette.onScrim}>
                  {chrome.subtitle}
                </Label>
                <SvgIcon name={chrome.filmstripVisible ? "chevron-up" : "chevron-down"} size={15} color={palette.onScrim} />
              </View>
            </Tap>
          ) : showTitle && chrome.title !== undefined ? (
            <Label
              role="title"
              oneLine
              align={chrome.back ? "center" : "start"}
              color={chrome.tone === "dark" ? palette.onScrim : palette.text}
            >
              {chrome.title}
            </Label>
          ) : null}
        </View>
        {count === 0 ? null : (
          <GlassSurface
            radius={(RAIL_BUTTON + RAIL_CAPSULE_PAD * 2) / 2}
            dark={ink.dark}
            interactive
            layout={{
              height: RAIL_BUTTON + RAIL_CAPSULE_PAD * 2,
              padding: RAIL_CAPSULE_PAD,
              flexDirection: "row",
              alignItems: "center",
            }}
          >
            {inline.map((action) =>
              action.menu && supportsMenus() && !action.disabled ? (
                nativeMenu(action, action.menu)
              ) : (
                <ChromeButton
                  key={action.id}
                  label={action.label}
                  icon={action.icon}
                  iconSize={topIconSize}
                  ink={ink}
                  active={action.active}
                  hideActiveDisc={action.id === "favourite"}
                  tint={action.tint}
                  disabled={action.disabled}
                  onPress={() => (action.menu !== undefined ? menuBelow(action.menu, action.id) : action.onPress?.())}
                  onHoldChange={holdCallout(action.label, action.icon)}
                />
              ),
            )}
            {inline[0]?.badge ? (
              <View
                isUserInteractionEnabled={false}
                layout={{
                  position: "absolute",
                  top: 2,
                  right: 2 + (count - 1) * RAIL_BUTTON,
                  minWidth: 17,
                  height: 17,
                  paddingHorizontal: 3,
                  alignItems: "center",
                  justifyContent: "center",
                }}
                style={{ cornerRadius: 9, background: css(palette.accentFill) }}
              >
                <Label role="micro" weight={600} color={palette.onAccent}>
                  {String(inline[0].badge)}
                </Label>
              </View>
            ) : null}
            {folded.length > 0 && supportsMenus() ? (
              nativeMenu({ id: "overflow", label: t("chrome.more"), icon: "ellipsis" }, foldedEntries(folded))
            ) : folded.length > 0 ? (
              <ChromeButton
                label={t("chrome.more")}
                icon="ellipsis"
                iconSize={topIconSize}
                ink={ink}
                onPress={() => menuBelow(foldedEntries(folded), "more")}
                onHoldChange={holdCallout(t("chrome.more"), "ellipsis")}
              />
            ) : null}
          </GlassSurface>
        )}
      </GlassCluster>
    </View>
  );
}

interface StudioBarProps {
  chrome: ScreenChrome;
  width: number;
  rail: boolean;
  secondLine: boolean;
  onToggle: () => void;
  onSearch: () => void;
  onBack: () => void;
  onMenu: (entries: readonly ChromeMenuEntry[], side: "left" | "right", id?: string) => void;
}

/** One lens, flat controls. A rail owns its own commands, leaving location in the pane. */
export function StudioBar({ chrome, width, rail, secondLine, onToggle, onSearch, onBack, onMenu }: StudioBarProps) {
  const t = useT();
  const { palette } = useTheme();
  const ink = useInk(false);
  const size = useTextSize(17, true);
  const dispatch = useWorkspaceDispatch();
  const rich = width >= 380 && size <= 19;
  const step = chrome.stepper;
  const showStep = step && (secondLine || width >= 600);
  const actions = rail ? [] : chrome.actions;
  const budget = Math.max(1, Math.floor((width - 32 - 88 - (chrome.selecting ? 0 : 88)) / 44));
  const inline = actions.length <= budget ? actions : actions.slice(0, budget - 1);
  const rest = actions.slice(inline.length);
  const location = chrome.location;
  const parent = step?.parent ?? chrome.subtitle;
  const title = chrome.title ?? "";
  const canOpen = !!location?.length || !!chrome.onTitlePress;
  const locationMenu = () => (location?.length ? onMenu(location, "left", "location") : chrome.onTitlePress?.());
  const pair = step ? (
    <View layout={{ height: 44, flexDirection: "row" }}>
      <ChromeButton
        label={t("chrome.previous_folder")}
        icon="chevron-left"
        iconSize={20}
        ink={ink}
        disabled={!step.previous}
        onPress={() => step.previous?.()}
      />
      <ChromeButton
        label={t("chrome.next_folder")}
        icon="chevron-right"
        iconSize={20}
        ink={ink}
        disabled={!step.next}
        onPress={() => step.next?.()}
      />
    </View>
  ) : null;
  const hasTwoLines = Boolean(parent && !secondLine && size <= 19);
  const pillHeight = hasTwoLines ? 52 : 44;
  const pillRadius = pillHeight / 2;
  return (
    <View layout={{ marginHorizontal: 16, alignItems: rail ? "flex-start" : "stretch" }}>
      <GlassSurface
        radius={pillRadius}
        interactive
        layout={{
          height: pillHeight,
          maxWidth: Math.max(120, width - 32),
          paddingLeft: rail ? 16 : 4,
          paddingRight: rail ? 14 : 4,
          flexDirection: "row",
          alignItems: "center",
        }}
      >
        {rail ? null : (
          <CrossFade contentKey={chrome.selecting ? "select" : chrome.back ? "back" : "sidebar"} durationMs={135}>
            {chrome.selecting ? (
              <ChromeButton
                label={t("chrome.cancel_selection")}
                icon="xmark"
                iconSize={20}
                ink={ink}
                onPress={() => chrome.onCancelSelection?.()}
              />
            ) : chrome.back ? (
              <ChromeButton label={t("chrome.back")} icon="chevron-left" iconSize={20} ink={ink} onPress={onBack} />
            ) : (
              <ChromeButton label={t("chrome.show_or_hide_sidebar")} icon="sidebar" iconSize={22} ink={ink} onPress={onToggle} />
            )}
          </CrossFade>
        )}
        <Tap
          label={[parent, title, canOpen ? t("chrome.location_menu") : ""].filter(Boolean).join(", ")}
          onTap={locationMenu}
          disabled={!canOpen}
          layout={{
            height: pillHeight,
            flex: rail ? undefined : 1,
            flexShrink: 1,
            paddingLeft: rail ? 0 : 4,
            flexDirection: "row",
            alignItems: "center",
            gap: 6,
          }}
        >
          <View layout={{ flexShrink: 1, justifyContent: "center", paddingVertical: hasTwoLines ? 2 : 0 }}>
            {hasTwoLines ? (
              <Label role="meta" oneLine color={palette.text2}>
                {parent!}
              </Label>
            ) : null}
            <Label role="title" oneLine weight={600} color={palette.text}>
              {title}
            </Label>
          </View>
          {canOpen ? (
            <View layout={{ flexShrink: 0 }}>
              <SvgIcon name="chevron-down" color={palette.text3} size={15} />
            </View>
          ) : null}
        </Tap>
        {showStep && !secondLine ? pair : null}
        {!rail && chrome.search && !chrome.selecting ? (
          <ChromeButton label={t("toolbar.search_library")} icon="search" iconSize={20} ink={ink} onPress={onSearch} />
        ) : null}
        {inline.map((action) =>
          action.id === "select" && rich ? (
            <Tap
              key={action.id}
              label={action.label}
              onTap={() => action.onPress?.()}
              layout={{ height: 44, minWidth: 64, paddingHorizontal: 6, flexShrink: 0, justifyContent: "center", alignItems: "center" }}
            >
              <Label role="body" weight={500} color={palette.accent} oneLine>
                {action.label}
              </Label>
            </Tap>
          ) : (
            <View key={action.id}>
              <ChromeButton
                label={action.label}
                icon={action.icon}
                iconSize={20}
                ink={ink}
                active={action.active}
                hideActiveDisc={action.id === "favourite"}
                disabled={action.disabled}
                tint={action.tint}
                onPress={() => (action.menu ? onMenu(action.menu, "right", action.id) : action.onPress?.())}
              />
              {action.badge ? (
                <View
                  isUserInteractionEnabled={false}
                  layout={{ position: "absolute", top: 0, right: 0, minWidth: 18, height: 18, alignItems: "center" }}
                  style={{ background: css(palette.accentFill), cornerRadius: 9 }}
                >
                  <Label role="meta" oneLine color={palette.onAccent}>
                    {String(action.badge)}
                  </Label>
                </View>
              ) : null}
            </View>
          ),
        )}
        {!rail && width >= 640 && !chrome.selecting && chrome.activeSection !== "assistant" ? (
          <ChromeButton
            label={t("nav.assistant")}
            icon="assistant"
            ink={ink}
            iconSize={20}
            onPress={() => dispatch({ kind: "openUtility", destination: "assistant" })}
          />
        ) : null}
        {rest.length ? (
          <ChromeButton
            label={t("chrome.more")}
            icon="ellipsis"
            ink={ink}
            iconSize={20}
            onPress={() => onMenu(foldedEntries(rest), "right", "more")}
          />
        ) : null}
      </GlassSurface>
      {step && secondLine ? (
        <View layout={{ height: 44, marginTop: 4, flexDirection: "row", alignItems: "center" }}>
          <Tap
            label={t("chrome.parent_path", { path: step.parent })}
            onTap={locationMenu}
            layout={{ flex: 1, height: 44, paddingLeft: 8, justifyContent: "center" }}
          >
            <Label role="meta" oneLine color={palette.text2}>
              {step.parent}
            </Label>
          </Tap>
          {pair}
        </View>
      ) : null}
    </View>
  );
}
