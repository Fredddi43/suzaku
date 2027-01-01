import { useLayoutEffect, useRef, type ReactNode } from "react";
import { Platform } from "nitro-ui-core";
import {
  View,
  ScrollView,
  ScrollViewContent,
  useKeyboardInset,
  type ViewRef,
  type ViewProps,
} from "nitro-ui-renderer";
import { useNavigation, type StackNavigationProp } from "nitro-ui-navigation";
import { useT } from "../../i18n/index.ts";
import { Label, Tap, css, useSafeFrame, useTheme } from "../kit.tsx";
import { SvgIcon, type IconName } from "../icons.tsx";
import { GlassIconDroplet, useInk } from "../chrome/ChromeGlass.tsx";
import { SheetRail, type SheetRailSegment } from "../chrome/Rail.tsx";
import {
  RAIL_DETECT_MIN_INSET,
  STATUS_ZONE_OPEN,
} from "../chrome/geometry.ts";
import { safeBottomPadding } from "../chrome/panelScrollEdge.ts";
import { useDismissOnNavigate } from "../chrome/ChromeContext.tsx";
import { choose, configureMenu, dismissKeyboard, supportsMenus } from "../nativeBridge.ts";
import type { RootRoutes } from "../routes.ts";

export function useTools() {
  const nav = useNavigation<StackNavigationProp<RootRoutes>>();
  return {
    nav,
    close: () => {
      void dismissKeyboard();
      nav.goBack();
    },
  };
}

type MenuProps = {
  title: string;
  /** What VoiceOver calls the button that opens the menu (defaults to the title). */
  label?: string;
  choices: readonly string[];
  groups?: readonly { title: string; choices: readonly string[] }[];
  selected?: string;
  destructive?: string;
  disabled?: readonly string[];
  onPick: (label: string) => void;
};
export function Menu({
  children,
  layout,
  onPick,
  ...options
}: MenuProps & { children: ReactNode; layout?: ViewProps["layout"] }) {
  const host = useRef<ViewRef>(null),
    callback = useRef(onPick);
  callback.current = onPick;
  const serialized = JSON.stringify(options);
  const generation = useRef(0);
  useDismissOnNavigate(() => { generation.current++; });
  useLayoutEffect(() => {
    const view = host.current;
    let mounted = true;
    if (view && supportsMenus()) configureMenu(view, serialized, (label) => { if (mounted) callback.current(label); });
    return () => {
      generation.current++;
      mounted = false;
      if (view && supportsMenus()) configureMenu(view, "");
    };
  }, [serialized]);
  if (!supportsMenus())
    return (
      <Tap
        layout={layout}
        label={options.label ?? options.title}
        onTap={async () => {
          const token = ++generation.current;
          const choices = options.choices.filter(choice => !options.disabled?.includes(choice));
          const picked = await choose(options.title, choices, options.destructive);
          if (picked && generation.current === token) callback.current(picked);
        }}
      >
        {children}
      </Tap>
    );
  return (
    <View ref={host} layout={layout}>
      {children}
    </View>
  );
}

export type { SheetRailSegment };

export function ToolSheet({
  title,
  back,
  apply,
  children,
  header,
  footer,
  railSegments,
}: {
  title: string;
  back?: () => void;
  apply?: () => void;
  children: ReactNode;
  header?: ReactNode;
  footer?: ReactNode;
  railSegments?: readonly SheetRailSegment[];
}) {
  const { palette: p } = useTheme();
  const t = useT();
  const ink = useInk(false);
  const { close } = useTools();
  const keyboard = useKeyboardInset();
  const { width, height, insets } = useSafeFrame();
  const sideInset = Math.max(insets.left, insets.right);
  const hasRail = sideInset > RAIL_DETECT_MIN_INSET && Math.abs(insets.left - insets.right) >= 24;
  const railEdge = insets.right >= insets.left ? "right" : "left";
  // Modal sheets sit below the screen top; clear the status ring while staying above the keyboard when typing.
  const baseRailTop = height > width ? 168 : STATUS_ZONE_OPEN + 4;
  const availableAboveKeyboard = Math.max(64, height - keyboard - insets.bottom - 20);
  const compactRailHeight = apply ? 108 : 48;
  const railTop = keyboard > 0 ? Math.min(baseRailTop, Math.max(16, availableAboveKeyboard - compactRailHeight)) : baseRailTop;
  const visibleRailSegments = keyboard > 0 || height < 520 ? undefined : railSegments;
  const contentPadLeft = 16;
  const contentPadRight = 16;
  const dismiss = back ?? close;
  const dismissLabel = back ? t("info.back") : t("common.cancel");
  return (
    <View
      layout={{
        flex: 1,
        paddingTop: 14,
        paddingLeft: insets.left,
        paddingRight: insets.right,
        paddingBottom: keyboard > 0 ? keyboard + insets.bottom : 0,
      }}
      style={{ background: css(p.bg) }}
    >
      <View
        layout={{
          minHeight: 52,
          flexDirection: "row",
          paddingLeft: contentPadLeft,
          paddingRight: contentPadRight,
          alignItems: "center",
        }}
      >
        {hasRail ? null : (
          <View layout={{ minWidth: 52, alignItems: "flex-start" }}>
            <GlassIconDroplet
              icon={back ? "chevron-left" : "xmark"}
              label={dismissLabel}
              diameter={44}
              iconSize={20}
              ink={ink}
              onPress={dismiss}
            />
          </View>
        )}
        <View layout={{ flex: 1 }}>
          <Label role="title" oneLine align={hasRail ? "start" : "center"} color={p.text}>
            {title}
          </Label>
        </View>
        {hasRail ? null : (
          <View layout={{ minWidth: 52, alignItems: "flex-end" }}>
            {apply ? (
              <GlassIconDroplet
                icon="check"
                label={t("common.apply")}
                diameter={44}
                iconSize={20}
                ink={ink}
                active
                onPress={apply}
              />
            ) : null}
          </View>
        )}
      </View>
      {header ? (
        <View layout={{ paddingLeft: contentPadLeft, paddingRight: contentPadRight, paddingBottom: 10 }}>
          {header}
        </View>
      ) : null}
      <View layout={{ flex: 1, overflow: "hidden" }}>
        <ScrollView contentInsetAdjustmentBehavior="never" layout={{ flex: 1 }}>
          <ScrollViewContent layout={{ paddingLeft: contentPadLeft, paddingRight: contentPadRight, paddingBottom: footer || keyboard > 0 ? 20 : Math.max(20, insets.bottom + 12) }}>
            {children}
          </ScrollViewContent>
        </ScrollView>
      </View>
      {footer ? (
        <View layout={{ paddingLeft: contentPadLeft, paddingRight: contentPadRight, paddingTop: 10, paddingBottom: keyboard > 0 ? 10 : safeBottomPadding(insets.bottom, 10, Platform.OS === "ios") }}>
          {footer}
        </View>
      ) : null}
      {hasRail ? (
        <SheetRail
          top={railTop}
          edge={railEdge}
          sideInset={sideInset}
          backIcon={back ? "chevron-left" : "xmark"}
          dismissLabel={dismissLabel}
          onDismiss={dismiss}
          onApply={apply}
          segments={visibleRailSegments}
        />
      ) : null}
    </View>
  );
}
export function Group({ title, children }: { title?: string; children: ReactNode }) {
  const { palette: p } = useTheme();
  return (
    <View layout={{ marginTop: 16 }}>
      {title ? (
        <View layout={{ marginBottom: 8 }}>
          <Label role="meta" weight={600} color={p.text2}>
            {title}
          </Label>
        </View>
      ) : null}
      <View
        layout={{ paddingHorizontal: 16, overflow: "hidden" }}
        style={{ background: css(p.row), cornerRadius: 16, cornerCurve: "continuous" }}
      >
        {children}
      </View>
    </View>
  );
}
export function Row({
  icon,
  title,
  detail,
  value,
  onTap,
  selected,
  menu,
  leading,
  trailing,
  danger,
  add,
}: {
  add?: boolean;
  icon?: IconName;
  title: string;
  detail?: string;
  value?: string;
  onTap?: () => void;
  selected?: boolean;
  menu?: Omit<MenuProps, "title" | "selected">;
  leading?: ReactNode;
  trailing?: ReactNode;
  danger?: boolean;
}) {
  const { palette: p } = useTheme();
  const dividerInset = leading ? 54 : icon ? 34 : 0;
  const body = (
    <View layout={{ minHeight: 54, flexDirection: "row", alignItems: "center", paddingVertical: 10, gap: 12 }}>
      {leading ?? (icon ? <SvgIcon name={icon} size={22} color={danger ? p.danger : p.accent} /> : null)}
      <View layout={{ flex: 1 }}>
        <Label role="body" weight={500} color={danger ? p.danger : p.text}>
          {title}
        </Label>
        {detail ? (
          <Label role="meta" color={p.text2} marginTop={2}>
            {detail}
          </Label>
        ) : null}
      </View>
      {value ? (
        <View layout={{ maxWidth: "46%" }}>
          <Label role="meta" lines={2} color={p.text2}>
            {value}
          </Label>
        </View>
      ) : null}
      {trailing}
      {add ? <SvgIcon name="plus" size={18} color={p.accent}/> : selected ? (
        <SvgIcon name="check" size={19} color={p.accent} />
      ) : menu || (onTap && selected === undefined) ? (
        <SvgIcon name={menu ? "chevron-down" : "chevron-right"} size={14} color={p.text3} />
      ) : null}
      <View
        layout={{ position: "absolute", left: dividerInset, right: -16, bottom: 0, height: 0.5 }}
        style={{ background: css(p.hair) }}
      />
    </View>
  );
  return menu ? (
    <Menu title={title} selected={value} {...menu}>
      {body}
    </Menu>
  ) : onTap ? (
    <Tap label={title + (detail ? ", " + detail : "")} onTap={onTap} haptic="selection">
      {body}
    </Tap>
  ) : (
    body
  );
}
