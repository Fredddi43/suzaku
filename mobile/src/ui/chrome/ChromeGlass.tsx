// Shared chrome controls. Rail controls use solid surfaces. Glass is for chrome only: the
// buttons INSIDE a capsule are flat taps (no glass inside glass). Every surface falls back to a
// high-opacity frosted fill when Liquid Glass is unavailable (iOS 18 / Android), so content never
// bleeds through unreadable chrome. Interactive capsules & buttons respond with native Liquid Glass
// touch grow/shimmer, subtle UIViewPropertyAnimator spring feedback, long-press label callouts,
// capsule finger-scrubbing, and crisp haptics.

import { useContext, useLayoutEffect, useMemo, useRef, type ReactNode } from "react";
import { isLiquidGlassSupported, LiquidGlassView } from "nitro-ui-glass";
import {
  GestureRecognizerState,
  LongPressGestureRecognizer,
  PanGestureRecognizer,
  TapGestureRecognizer,
  Text,
  View,
  type Animator,
  type ViewProps,
  type ViewRef,
} from "nitro-ui-renderer";

type AnyGesture = NonNullable<ViewProps["gestureRecognizers"]>[number];
import { useT } from "../../i18n/index.ts";
import { SvgIcon, type IconName } from "../icons.tsx";
import { Label, GlassCluster, css, glassStyle, useTheme, withAlpha } from "../kit.tsx";
import { AnimatedPresence, popScale, pulseScale, runSpring } from "../motion.tsx";
import { configureButton, triggerHaptic } from "../nativeBridge.ts";
import { useAccessibility } from "../accessibility.ts";
import { rgba, type RGBA } from "../../theme.ts";
import { SolidControls } from "./ChromeContext.tsx";
import { compactGlyphFontSize } from "./geometry.ts";
import { resolveGlassMaterial, type GlassVariant } from "./glassMaterial.ts";

export interface Ink {
  readonly dark: boolean;
  readonly ink: RGBA;
  readonly inkDim: RGBA;
}

export function useInk(dark: boolean): Ink {
  const { palette } = useTheme();
  const ink = dark ? palette.onScrim : palette.text;
  return { dark, ink, inkDim: withAlpha(ink, 0.38) };
}

/** Floating Liquid Glass label callout shown when long-pressing or scrubbing icon-only chrome. */
export interface ChromeCalloutState {
  readonly label: string;
  readonly icon?: IconName;
  /** Which side the trigger sits on: right/left edge rail or top bar. */
  readonly side: "left" | "right" | "top";
  /** Distance from that screen edge to the callout pill. */
  readonly inset: number;
  /** Vertical center Y (for rail) or horizontal center X (for top bar). */
  readonly anchor: number;
}

/** Shared hook building Tap + optional LongPress (hold preview) + optional Pan (capsule scrub). */
function useChromeGestures(options: {
  readonly disabled: boolean;
  readonly onTap?: () => void;
  readonly onHoldChange?: (holding: boolean) => void;
  readonly pan?: PanGestureRecognizer;
}): AnyGesture[] | undefined {
  const tapRef = useRef(options.onTap);
  tapRef.current = options.onTap;
  const holdRef = useRef(options.onHoldChange);
  holdRef.current = options.onHoldChange;
  const hasTap = !options.disabled && options.onTap !== undefined;
  const hasHold = !options.disabled && options.onHoldChange !== undefined;
  const pan = options.pan;

  return useMemo(() => {
    const list: AnyGesture[] = [];
    if (hasTap) {
      const tapper = new TapGestureRecognizer();
      tapper.onTap = () => tapRef.current?.();
      list.push(tapper);
    }
    if (hasHold) {
      const presser = new LongPressGestureRecognizer();
      // With simultaneous `(LongPress, Pan)` enabled via NitroUI's cross-platform
      // `shouldRecognizeSimultaneouslyWith` relation, a 0.20s hold opens the title callout
      // and hands off cleanly to 1:1 capsule scrubbing the instant the finger slides.
      presser.minimumPressDuration = 0.20;
      presser.allowableMovement = 24;
      if (pan !== undefined) {
        presser.shouldRecognizeSimultaneouslyWith = (_self, other) => other === pan;
      }
      presser.onLongPress = (recognizer) => {
        const s = recognizer.state;
        if (s === GestureRecognizerState.Began) holdRef.current?.(true);
        else if (s === GestureRecognizerState.Ended || s === GestureRecognizerState.Cancelled || s === GestureRecognizerState.Failed) {
          holdRef.current?.(false);
        }
      };
      list.push(presser);
    }
    if (pan !== undefined && hasTap) list.push(pan);
    return list.length > 0 ? list : undefined;
  }, [hasTap, hasHold, pan]);
}

/** Groups horizontal floating Liquid Glass pills inside one shared container for native lens merging. */
export function GlassPillGroup({ children, spacing = 8, layout }: { readonly children: ReactNode; readonly spacing?: number; readonly layout?: ViewProps["layout"] }) {
  return (
    <GlassCluster spacing={spacing} layout={layout}>
      {children}
    </GlassCluster>
  );
}

export { SolidControls };

export type { GlassVariant };

export interface GlassSurfaceProps {
  readonly radius: number;
  readonly dark?: boolean;
  /** Material treatment: `nav` (default light/dark navigation glass), `media` (dark clear overlay), `sheet` (document protection). */
  readonly variant?: GlassVariant;
  readonly interactive?: boolean;
  /** Enable native UIKit glass transition animation on stateful tint/effect changes. */
  readonly animated?: boolean;
  readonly tint?: RGBA;
  readonly layout?: ViewProps["layout"];
  readonly children?: ReactNode;
  readonly onTap?: () => void;
  readonly onHoldChange?: (holding: boolean) => void;
  readonly gestureRecognizers?: ViewProps["gestureRecognizers"];
  readonly opacity?: number;
}

/** One Liquid Glass lens (regular, or dark clear in the Viewer) with an opaque elevated fallback on iOS 18 / Android. */
export function GlassSurface({
  radius,
  dark = false,
  variant,
  interactive = false,
  animated = false,
  tint,
  layout,
  children,
  onTap,
  onHoldChange,
  gestureRecognizers,
  opacity,
}: GlassSurfaceProps) {
  const theme = useTheme();
  const builtGestures = useChromeGestures({ disabled: false, onTap, onHoldChange });
  const gestures = gestureRecognizers ?? builtGestures;
  const { reduceTransparency } = useAccessibility();
  const solid = useContext(SolidControls);
  const material = useMemo(
    () =>
      resolveGlassMaterial({
        variant,
        dark,
        mode: theme.mode,
        supported: isLiquidGlassSupported,
        reduceTransparency,
        solid,
        tint,
        palettePanel: theme.palette.panel,
        glassFill: theme.glass.fill,
      }),
    [variant, dark, theme.mode, reduceTransparency, solid, tint, theme.palette.panel, theme.glass.fill],
  );
  if (!material.useNativeGlass) {
    return (
      <View
        style={{
          cornerRadius: radius,
          cornerCurve: "continuous",
          background: material.fallbackBackground,
          borderColor: material.fallbackBorderColor,
          boxShadow: [{ offsetX: 0, offsetY: 2, blurRadius: 8, color: material.fallbackShadowColor }],
          opacity: opacity ?? 1,
        }}
        layout={{ ...layout, borderWidth: 1 }}
        gestureRecognizers={gestures}
      >
        {children}
      </View>
    );
  }
  return (
    <LiquidGlassView
      animated={animated}
      interactive={interactive}
      effect={material.effect}
      colorScheme={material.colorScheme}
      tintColor={material.tintColor}
      style={{ ...glassStyle(theme, dark, radius, undefined), cornerCurve: "continuous", opacity: opacity ?? 1 }}
      layout={{ ...layout, borderWidth: 0 }}
      gestureRecognizers={gestures}
    >
      {children}
    </LiquidGlassView>
  );
}

export interface ChromeButtonProps {
  readonly label?: string;
  readonly icon: IconName;
  /** Optional compact text glyph rendered instead of `icon` (e.g. `1×` playback speed). */
  readonly text?: string;
  readonly onPress: () => void;
  readonly ink: Ink;
  readonly size?: number;
  readonly iconSize?: number;
  readonly active?: boolean;
  /** Suppress the static disc background when a shared `SlidingIndicator` renders behind this button. */
  readonly hideActiveDisc?: boolean;
  readonly disabled?: boolean;
  readonly tint?: RGBA;
  /** Called on touch-and-hold begin/end so icon-only chrome pops up a Liquid Glass label callout. */
  readonly onHoldChange?: (holding: boolean) => void;
  /** Optional capsule scrub pan recognizer attached alongside tap & long-press. */
  readonly panGesture?: PanGestureRecognizer;
  /** Optional text under the icon. */
  readonly children?: ReactNode;
  readonly layout?: ViewProps["layout"];
}

/** A flat 44pt icon button for use inside a glass capsule, with tactile spring press, long-press hold preview, & haptic feedback. */
export function ChromeButton({
  label,
  icon,
  text,
  onPress,
  ink,
  size = 44,
  iconSize = 25,
  active = false,
  hideActiveDisc = false,
  disabled = false,
  tint,
  onHoldChange,
  panGesture,
  layout,
  children,
}: ChromeButtonProps) {
  const { palette } = useTheme();
  // Scale ONLY the inner icon wrapper so the outer gesture-hosting view's coordinate space stays
  // 1:1 unscaled for accurate PanGestureRecognizer.translation(view) during scrubbing.
  const buttonRef=useRef<ViewRef>(null);
  useLayoutEffect(() => configureButton(buttonRef.current, label ?? icon, active, disabled), [label, icon, active, disabled]);
  const glyphRef = useRef<ViewRef>(null);
  const handlePress = () => {
    if (disabled) return;
    if (icon === "heart-outline") {
      popScale(glyphRef.current, 1.24);
      void triggerHaptic("success");
    } else {
      pulseScale(glyphRef.current, 0.90);
      void triggerHaptic("selection");
    }
    onPress();
  };
  const handleHold = disabled || onHoldChange === undefined ? undefined : (holding: boolean) => {
    if (holding) {
      void triggerHaptic("light");
      runSpring(glyphRef.current, "loupe", () => { glyphRef.current?.setScale(1.12, 1.12, 1); });
    } else {
      runSpring(glyphRef.current, "snap", () => { glyphRef.current?.setScale(1, 1, 1); });
    }
    onHoldChange(holding);
  };
  const gestures = useChromeGestures({ disabled, onTap: handlePress, onHoldChange: handleHold, pan: panGesture });
  const color = tint ?? (active ? (ink.dark ? palette.onScrim : palette.accent) : ink.ink);
  const disc = ink.dark ? rgba(255, 255, 255, 0.16) : palette.accentSoft;
  return (
    <View
      ref={buttonRef}
      layout={{ width: size, height: size, justifyContent: "center", alignItems: "center", flexShrink: 0, ...layout }}
      style={{ cornerRadius: size / 2, background: active && !hideActiveDisc ? css(disc) : undefined, opacity: disabled ? 0.4 : 1 }}
      gestureRecognizers={gestures}
    >
      <View ref={glyphRef} isUserInteractionEnabled={false} layout={{ justifyContent: "center", alignItems: "center" }}>
        {text !== undefined ? (
          <Text
            fontSize={compactGlyphFontSize(text)}
            lineHeight={Math.round(compactGlyphFontSize(text) * 1.25)}
            fontWeight="semibold"
            color={css(color)}
            textAlign="center"
            numberOfLines={1}
            iosRenderer="core-text"
            layout={{ maxWidth: size - 4 }}
          >
            {text}
          </Text>
        ) : (
          <SvgIcon name={icon} color={color} size={iconSize} />
        )}
        {children}
      </View>
    </View>
  );
}

/** A circular interactive Liquid Glass button (Back, Search) with spring press feedback, long-press callout, & stateful glass animation. */
export function GlassIconDroplet({
  icon,
  label: labelOverride,
  onPress,
  ink,
  diameter = 48,
  iconSize,
  active = false,
  tint,
  disabled = false,
  onHoldChange,
}: {
  readonly icon: IconName;
  readonly label?: string;
  readonly onPress: () => void;
  readonly ink: Ink;
  readonly diameter?: number;
  readonly iconSize?: number;
  readonly active?: boolean;
  readonly tint?: RGBA;
  readonly disabled?: boolean;
  readonly onHoldChange?: (holding: boolean) => void;
}) {
  const { palette } = useTheme();
  const t = useT();
  const ref = useRef<ViewRef>(null);
  const glyphRef = useRef<ViewRef>(null);
  const label =
    labelOverride ??
    (icon === "chevron-left"
      ? t("chrome.back")
      : icon === "xmark"
        ? t("common.close")
        : icon === "check"
          ? t("common.apply")
          : icon === "sidebar"
            ? active
              ? t("chrome.hide_sidebar")
              : t("chrome.show_sidebar")
            : icon === "search"
              ? t("nav.search")
              : icon);
  useLayoutEffect(() => configureButton(ref.current, label, active, disabled), [label, active, disabled]);
  const resolvedIconSize = iconSize ?? (diameter >= 54 ? 26 : diameter >= 48 ? 25 : 23);
  const handlePress = () => {
    if (disabled) return;
    if (!isLiquidGlassSupported) pulseScale(ref.current, 0.94);
    else pulseScale(glyphRef.current, 0.88);
    void triggerHaptic("light");
    onPress();
  };
  const handleHold = disabled || onHoldChange === undefined ? undefined : (holding: boolean) => {
    if (holding) {
      void triggerHaptic("light");
      runSpring(ref.current, "loupe", () => { ref.current?.setScale(1.08, 1.08, 1); });
    } else {
      runSpring(ref.current, "snap", () => { ref.current?.setScale(1, 1, 1); });
    }
    onHoldChange(holding);
  };
  return (
    <View ref={ref} layout={{ width: diameter, height: diameter, flexShrink: 0 }}>
      <GlassSurface
        radius={diameter / 2}
        dark={ink.dark}
        interactive={!disabled}
        animated
        tint={active ? palette.accentFill : undefined}
        onTap={disabled ? undefined : handlePress}
        onHoldChange={handleHold}
        layout={{ width: diameter, height: diameter, justifyContent: "center", alignItems: "center", flexShrink: 0 }}
        opacity={disabled ? 0.45 : 1}
      >
        <View ref={glyphRef} isUserInteractionEnabled={false} layout={{ justifyContent: "center", alignItems: "center" }}>
          <SvgIcon name={icon} color={active ? palette.onAccent : tint ?? ink.ink} size={resolvedIconSize} />
        </View>
      </GlassSurface>
    </View>
  );
}

const CALLOUT_H = 44;

export interface ChromeCalloutProps {
  readonly callout: ChromeCalloutState | null;
  readonly windowWidth: number;
  readonly windowHeight: number;
  readonly topInset: number;
  readonly bottomInset: number;
  readonly ink: Ink;
}

/**
 * Floating Liquid Glass label HUD rendered beside the Duo Rail (or below TopBar) on long-press
 * or capsule scrubbing. Updates position smoothly with 0ms delay when sliding across adjacent icons
 * and never intercepts touches (`isUserInteractionEnabled={false}`).
 */
export function ChromeCallout({ callout, windowWidth, windowHeight, topInset, bottomInset, ink }: ChromeCalloutProps) {
  const { palette } = useTheme();
  const last = useRef<ChromeCalloutState | null>(null);
  if (callout !== null) last.current = callout;
  const shown = callout ?? last.current;

  const posRef = useRef<ViewRef>(null);
  const animRef = useRef<Animator | null>(null);
  const wasVisible = useRef(false);
  const prevSide = useRef<ChromeCalloutState["side"] | null>(null);

  const clampedY = shown === null
    ? 0
    : shown.side === "top"
      ? shown.inset
      : Math.max(topInset + 8, Math.min(Math.round(shown.anchor - CALLOUT_H / 2), windowHeight - bottomInset - CALLOUT_H - 8));

  useLayoutEffect(() => {
    const view = posRef.current;
    const isVisible = callout !== null;
    if (view === null || shown === null) {
      wasVisible.current = isVisible;
      return;
    }
    if (shown.side === "top") {
      view.setTranslation(0, 0, 0);
      prevSide.current = shown.side;
      wasVisible.current = isVisible;
      return;
    }
    if (!wasVisible.current || prevSide.current !== shown.side || !isVisible) {
      prevSide.current = shown.side;
      wasVisible.current = isVisible;
      view.setTranslation(0, clampedY, 0);
      return;
    }
    wasVisible.current = isVisible;
    try { animRef.current?.stopAnimation(true); } catch { /* ignore */ }
    animRef.current = runSpring(view, "snap", () => {
      view.setTranslation(0, clampedY, 0);
    });
  }, [clampedY, shown, callout]);

  if (shown === null) return null;

  const from = shown.side === "right" ? "scaleFromRight" : shown.side === "left" ? "scaleFromLeft" : "scaleFromTop";

  const wrapperLayout: ViewProps["layout"] = shown.side === "top"
    ? {
        position: "absolute",
        top: clampedY,
        left: 16,
        right: 16,
        alignItems: "center",
      }
    : {
        position: "absolute",
        top: 0,
        ...(shown.side === "right" ? { right: shown.inset } : { left: shown.inset }),
        maxWidth: Math.max(156, windowWidth - shown.inset - 16),
      };

  return (
    <View ref={posRef} isUserInteractionEnabled={false} layout={wrapperLayout}>
      <AnimatedPresence show={callout !== null} from={from} preset="snap" exitMs={85} isUserInteractionEnabled={false}>
        <GlassSurface
          radius={CALLOUT_H / 2}
          dark={ink.dark}
          variant={ink.dark ? "media" : "nav"}
          layout={{ height: CALLOUT_H, paddingHorizontal: 16, flexDirection: "row", alignItems: "center" }}
        >
          {shown.icon !== undefined ? (
            <View layout={{ marginRight: 9 }}>
              <SvgIcon name={shown.icon} color={ink.dark ? palette.onScrim : palette.accent} size={18} />
            </View>
          ) : null}
          <Label role="body" weight={600} oneLine color={ink.ink}>
            {shown.label}
          </Label>
        </GlassSurface>
      </AnimatedPresence>
    </View>
  );
}
