// The vertical navigation rail that lives INSIDE the Duo's physical side strip, below the system
// status cluster (including expanded Live Activities). Horizontally aligned to `railAxisInset` so
// the control capsules sit dead-centre under the Dynamic Island, clock and Wi-Fi ring. When a bottom
// nav group is present, the top group packs down into comfortable thumb reach while always staying
// clear of `topStart`. Supports capsule finger-scrubbing (1:1 lifted glass
// loupe + rubber-band ends + haptic slot ticks) and long-press floating glass label callouts on
// every icon-only button.

import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { GestureRecognizerState, PanGestureRecognizer, View, type Animator, type ViewRef } from "nitro-ui-renderer";
import { GlassCluster, css, useTheme } from "../kit.tsx";
import { useT } from "../../i18n/index.ts";
import type { IconName } from "../icons.tsx";
import { AnimatedPresence, SlidingIndicator, isReduceMotion, runSpring, type SlidingIndicatorHandle } from "../motion.tsx";
import { triggerHaptic } from "../nativeBridge.ts";
import { rgba } from "../../theme.ts";
import { useDismissOnNavigate } from "./ChromeContext.tsx";
import type { ChromeAction, ChromeMenuEntry, ScreenChrome } from "./ChromeContext.tsx";
import { ChromeButton, GlassIconDroplet, GlassSurface, useInk, type ChromeCalloutState } from "./ChromeGlass.tsx";
import type { MenuAnchor } from "./ChromeMenu.tsx";
import { clampScrubOffset, scrubSlotIndex } from "./gestures.ts";
import {
  RAIL_CAPSULE_PAD, RAIL_BUTTON, RAIL_CAPSULE_W, RAIL_DROPLET, RAIL_GAP_CLUSTER, RAIL_GAP_SEARCH, capsuleHeight, foldedMenuEntries, railAxisInset,
  type ChromeMode, type RailPlan,
} from "./geometry.ts";
import { SECTIONS, sectionLabel, type SectionId } from "./sections.ts";

type RailMode = Extract<ChromeMode, { kind: "rail" }>;

/** A folded action becomes its menu entries (for pure container menus), or one labeled row that runs it. */
export function foldedEntries(folded: readonly ChromeAction[], anchor?: MenuAnchor): ChromeMenuEntry[] {
  return foldedMenuEntries<ChromeMenuEntry, ChromeAction, MenuAnchor>(folded, anchor);
}

interface ScrubSlot {
  readonly label: string;
  readonly icon: IconName;
  readonly centerY: number;
  readonly disabled?: boolean;
  readonly commit: () => void;
}

/**
 * Builds one vertical PanGestureRecognizer per slot in a Rail glass capsule so sliding a finger
 * along the capsule tracks 1:1 with a lifted Liquid Glass loupe, updates the floating label
 * callout at 0ms delay, ticks haptics on every slot crossing, and commits on release.
 */
function useVerticalCapsuleScrub(options: {
  readonly slots: readonly ScrubSlot[];
  readonly restIndex: number;
  readonly settleToCommitted: boolean;
  readonly indicatorRef: React.RefObject<SlidingIndicatorHandle | null>;
  readonly side: "left" | "right";
  readonly strip: number;
  readonly onCallout: (callout: ChromeCalloutState | null) => void;
}): {
  readonly pans: readonly (PanGestureRecognizer | undefined)[];
  readonly holdHandlers: readonly ((holding: boolean) => void)[];
  readonly hoveredIndex: number;
} {
  const [hoveredIndex, setHoveredIndex] = useState(-1);
  const hoveredRef = useRef(-1);
  const panActiveRef = useRef(false);
  const holdSlotRef = useRef(-1);
  const panTookOverHoldRef = useRef(false);
  const live = useRef(options);
  live.current = options;
  const count = options.slots.length;

  const cancel = () => {
    if (!panActiveRef.current && holdSlotRef.current < 0 && hoveredRef.current < 0) return;
    panActiveRef.current = false;
    panTookOverHoldRef.current = false;
    holdSlotRef.current = -1;
    hoveredRef.current = -1;
    setHoveredIndex(-1);
    const { indicatorRef, restIndex, onCallout } = live.current;
    indicatorRef.current?.settle(restIndex);
    onCallout(null);
  };
  const layoutKey = options.slots.map(slot => slot.label + "/" + slot.centerY).join("|");
  useDismissOnNavigate(cancel);
  useLayoutEffect(cancel, [layoutKey, options.side, options.restIndex]);
  useEffect(() => () => { live.current.onCallout(null); }, []);

  const holdHandlers = useMemo(() => {
    return Array.from({ length: count }, (_, slotIndex) => (holding: boolean) => {
      const { slots, restIndex, indicatorRef, side, strip, onCallout } = live.current;
      if (holding) {
        if (panActiveRef.current) return;
        panTookOverHoldRef.current = false;
        holdSlotRef.current = slotIndex;
        hoveredRef.current = slotIndex;
        setHoveredIndex(slotIndex);
        if (slots.length >= 2) {
          indicatorRef.current?.scrubTo(slotIndex * RAIL_BUTTON, true);
        }
        const slot = slots[slotIndex];
        if (slot !== undefined) {
          onCallout({ label: slot.label, icon: slot.icon, side, inset: strip + 12, anchor: slot.centerY });
        }
        return;
      }
      if (holdSlotRef.current === slotIndex) holdSlotRef.current = -1;
      // If a simultaneous Pan scrub took over (even if Pan already ended first on the same touch-up),
      // skip hold-release cleanup so the indicator never snaps back to the previous restIndex.
      if (panActiveRef.current || panTookOverHoldRef.current) {
        if (!panActiveRef.current) panTookOverHoldRef.current = false;
        return;
      }
      hoveredRef.current = -1;
      setHoveredIndex(-1);
      onCallout(null);
      if (slots.length >= 2) {
        indicatorRef.current?.settle(restIndex);
      }
    });
  }, [count]);

  const pans = useMemo(() => {
    if (count < 2) return Array<PanGestureRecognizer | undefined>(count).fill(undefined);
    return Array.from({ length: count }, (_, startIndex) => {
      const pan = new PanGestureRecognizer();
      pan.maximumNumberOfTouches = 1;
      pan.gestureRecognizerShouldBegin = (recognizer, view) => {
        if (holdSlotRef.current !== -1) return true;
        const v = recognizer.velocity(view);
        const t = recognizer.translation(view);
        return Math.abs(v.y) >= Math.abs(v.x) * 0.45 || Math.abs(t.y) >= 3;
      };
      pan.onPan = (recognizer, view) => {
        const { slots, restIndex, settleToCommitted, indicatorRef, side, strip, onCallout } = live.current;
        if (slots.length === 0) return;
        const state = recognizer.state;
        const t = recognizer.translation(view);
        const rawPx = startIndex * RAIL_BUTTON + t.y;
        const maxPx = (slots.length - 1) * RAIL_BUTTON;

        if (state === GestureRecognizerState.Began) {
          panActiveRef.current = true;
          if (holdSlotRef.current !== -1) panTookOverHoldRef.current = true;
          const visualPx = clampScrubOffset(rawPx, maxPx, 10);
          const initialIdx = scrubSlotIndex(rawPx, RAIL_BUTTON, slots.length, 0);
          const changed = hoveredRef.current !== initialIdx;
          hoveredRef.current = initialIdx;
          setHoveredIndex(initialIdx);
          indicatorRef.current?.scrubTo(visualPx, true);
          if (changed) void triggerHaptic("selection");
          const slot = slots[initialIdx];
          if (slot !== undefined) {
            onCallout({ label: slot.label, icon: slot.icon, side, inset: strip + 12, anchor: slot.centerY });
          }
          return;
        }

        if (!panActiveRef.current) return;
        if (state === GestureRecognizerState.Changed) {
          const cancelled = Math.abs(t.x) > 84;
          const visualPx = clampScrubOffset(rawPx, maxPx, 10);
          indicatorRef.current?.scrubTo(visualPx, !cancelled);
          if (cancelled) {
            if (hoveredRef.current !== -1) {
              hoveredRef.current = -1;
              setHoveredIndex(-1);
              onCallout(null);
            }
            return;
          }
          const next = scrubSlotIndex(rawPx, RAIL_BUTTON, slots.length, 0);
          if (next !== hoveredRef.current) {
            hoveredRef.current = next;
            setHoveredIndex(next);
            void triggerHaptic("selection");
            const slot = slots[next];
            if (slot !== undefined) {
              onCallout({ label: slot.label, icon: slot.icon, side, inset: strip + 12, anchor: slot.centerY });
            }
          }
          return;
        }

        if (state === GestureRecognizerState.Ended || state === GestureRecognizerState.Cancelled || state === GestureRecognizerState.Failed) {
          panActiveRef.current = false;
          if (holdSlotRef.current === -1) panTookOverHoldRef.current = false;
          hoveredRef.current = -1;
          setHoveredIndex(-1);
          onCallout(null);
          const cancelled = state !== GestureRecognizerState.Ended || Math.abs(t.x) > 84;
          if (!cancelled) {
            const v = recognizer.velocity(view);
            const finalIdx = scrubSlotIndex(rawPx, RAIL_BUTTON, slots.length, v.y);
            const target = slots[finalIdx];
            indicatorRef.current?.settle(settleToCommitted ? finalIdx : restIndex);
            if (target !== undefined && target.disabled !== true) {
              target.commit();
            }
            return;
          }
          indicatorRef.current?.settle(restIndex);
        }
      };
      return pan;
    });
  }, [count]);

  return { pans, holdHandlers, hoveredIndex };
}

export interface RailProps {
  readonly mode: RailMode;
  readonly plan: RailPlan<ChromeAction>;
  readonly chrome: ScreenChrome;
  readonly topStart: number;
  readonly bottomEnd: number;
  readonly sidebarDocked: boolean;
  readonly onBack: () => void;
  readonly onSection: (id: SectionId) => void;
  readonly onSearch: () => void;
  readonly onToggleSidebar: () => void;
  readonly sectionMenu: readonly ChromeMenuEntry[];
  readonly onMenu: (entries: readonly ChromeMenuEntry[], anchor: MenuAnchor, id?: string) => void;
  readonly onCallout: (callout: ChromeCalloutState | null) => void;
}

export function Rail({
  mode,
  plan,
  chrome,
  topStart,
  bottomEnd,
  sidebarDocked,
  onBack,
  onSection,
  onSearch,
  onToggleSidebar,
  sectionMenu,
  onMenu,
  onCallout,
}: RailProps) {
  const t = useT();
  const { mode: themeMode, palette } = useTheme();
  const ink = useInk(chrome.tone === "dark");
  const strip = mode.stripWidth;
  const side = mode.edge === "right" ? "right" : "left";
  const axis = railAxisInset(strip);
  const edgeOffset = Math.round(axis - RAIL_CAPSULE_W / 2);
  const horizontalPin = mode.edge === "right" ? { right: edgeOffset } : { left: edgeOffset };
  const anchorAt = (y: number, align: "top" | "bottom"): MenuAnchor => ({ side, inset: strip + 8, y, align });
  const menuAt = (entries: readonly ChromeMenuEntry[], y: number, align: "top" | "bottom", id?: string) =>
    onMenu(entries, anchorAt(y, align), id);

  const hasBack = plan.top.some((item) => item.kind === "back");
  const secondaryItems = plan.secondaryTop;
  const railMountedRef = useRef(false);
  useEffect(() => { railMountedRef.current = true; }, []);
  const prevSecondaryRef = useRef(secondaryItems);
  const [exitingSecondary, setExitingSecondary] = useState<typeof secondaryItems>([]);
  useLayoutEffect(() => {
    if (secondaryItems.length > 0) {
      prevSecondaryRef.current = secondaryItems;
      if (exitingSecondary.length > 0) setExitingSecondary([]);
      return;
    }
    if (prevSecondaryRef.current.length > 0) {
      const snapshot = prevSecondaryRef.current;
      prevSecondaryRef.current = [];
      setExitingSecondary(snapshot);
    }
  }, [secondaryItems, exitingSecondary.length]);
  useEffect(() => {
    if (secondaryItems.length > 0 || exitingSecondary.length === 0) return;
    // Keep the container span and exiting snapshot alive across both the 135ms fade-out
    // and the 320ms spring on the primary action capsule below it.
    const timer = setTimeout(() => setExitingSecondary([]), 340);
    return () => clearTimeout(timer);
  }, [secondaryItems.length, exitingSecondary.length]);
  const renderedSecondary =
    secondaryItems.length > 0
      ? secondaryItems
      : exitingSecondary.length > 0
        ? exitingSecondary
        : prevSecondaryRef.current;
  const capsuleItems = plan.top.filter((item) => item.kind !== "back");
  const bottomStart = bottomEnd - plan.bottomHeight;
  // Anchor the top navigation & contextual action cluster cleanly below the Duo status cluster,
  // avoiding a dead void in the upper rail while bottom navigation stays in thumb reach.
  const topGroupY = topStart;
  const secondaryOffsetY = hasBack ? RAIL_DROPLET + RAIL_GAP_CLUSTER : 0;
  const secondaryTop = topGroupY + secondaryOffsetY;
  const secondaryHeight = capsuleHeight(secondaryItems.length);
  const capsuleOffsetY =
    (hasBack ? RAIL_DROPLET + RAIL_GAP_CLUSTER : 0) +
    (secondaryItems.length > 0 ? secondaryHeight + RAIL_GAP_CLUSTER : 0);
  const capsuleTop = topGroupY + capsuleOffsetY;

  const hasSearch = plan.bottom.some((item) => item.kind === "search");
  const navItems = plan.bottom.filter((item) => item.kind !== "search");
  const activeSection = SECTIONS.find((section) => section.id === chrome.activeSection);
  const activeNavIndex = navItems.findIndex((item) => {
    if (item.kind === "sidebarToggle") return sidebarDocked;
    if (item.kind === "section") return chrome.activeSection === item.section.id;
    if (item.kind === "sectionMenu") return activeSection !== undefined;
    return false;
  });

  const navIndicatorRef = useRef<SlidingIndicatorHandle>(null);
  const secondaryIndicatorRef = useRef<SlidingIndicatorHandle>(null);
  const topIndicatorRef = useRef<SlidingIndicatorHandle>(null);
  const capsulePosRef = useRef<ViewRef>(null);
  const capsuleAnimRef = useRef<Animator | null>(null);
  const capsuleInitializedRef = useRef(false);
  const navPosRef = useRef<ViewRef>(null);
  const navAnimRef = useRef<Animator | null>(null);
  const navInitializedRef = useRef(false);

  useLayoutEffect(() => {
    const view = capsulePosRef.current;
    if (view === null) {
      capsuleInitializedRef.current = false;
      return;
    }
    try { capsuleAnimRef.current?.stopAnimation(true); } catch { /* detached */ }
    capsuleAnimRef.current = null;
    if (!capsuleInitializedRef.current || isReduceMotion()) {
      capsuleInitializedRef.current = true;
      view.setTranslation(0, capsuleOffsetY, 0);
      return;
    }
    capsuleAnimRef.current = runSpring(view, "move", () => {
      view.setTranslation(0, capsuleOffsetY, 0);
    });
    return () => {
      try { capsuleAnimRef.current?.stopAnimation(true); } catch { /* detached */ }
      capsuleAnimRef.current = null;
    };
  }, [capsuleOffsetY, capsuleItems.length > 0]);

  const navOffsetY = hasSearch ? -(RAIL_DROPLET + RAIL_GAP_SEARCH) : 0;
  useLayoutEffect(() => {
    const view = navPosRef.current;
    if (view === null) {
      navInitializedRef.current = false;
      return;
    }
    try { navAnimRef.current?.stopAnimation(true); } catch { /* detached */ }
    navAnimRef.current = null;
    if (!navInitializedRef.current || isReduceMotion()) {
      navInitializedRef.current = true;
      view.setTranslation(0, navOffsetY, 0);
      return;
    }
    navAnimRef.current = runSpring(view, "move", () => {
      view.setTranslation(0, navOffsetY, 0);
    });
    return () => {
      try { navAnimRef.current?.stopAnimation(true); } catch { /* detached */ }
      navAnimRef.current = null;
    };
  }, [navOffsetY, navItems.length > 0]);

  const secondarySlots: ScrubSlot[] = secondaryItems.map((item, i) => {
    const y = secondaryTop + RAIL_CAPSULE_PAD + i * RAIL_BUTTON;
    const centerY = y + RAIL_BUTTON / 2;
    if (item.kind === "more") {
      return {
        label: t("chrome.video_controls"),
        icon: "ellipsis",
        centerY,
        commit: () => menuAt(foldedEntries(item.folded, anchorAt(y, "top")), y, "top", "secondary-more"),
      };
    }
    if (item.kind === "action") {
      const action = item.action;
      return {
        label: action.label,
        icon: action.icon,
        centerY,
        disabled: action.disabled,
        commit: () =>
          action.menu !== undefined
            ? menuAt(action.menu, y, "top", action.id)
            : action.onPressWithAnchor !== undefined
              ? action.onPressWithAnchor(anchorAt(y, "top"))
              : action.onPress?.(),
      };
    }
    return { label: "", icon: "ellipsis", centerY, disabled: true, commit: () => undefined };
  });

  const topSlots: ScrubSlot[] = capsuleItems.map((item, i) => {
    const y = capsuleTop + RAIL_CAPSULE_PAD + i * RAIL_BUTTON;
    const centerY = y + RAIL_BUTTON / 2;
    if (item.kind === "more") {
      return {
        label: t("chrome.more"),
        icon: "ellipsis",
        centerY,
        commit: () => menuAt(foldedEntries(item.folded, anchorAt(y, "top")), y, "top", "more"),
      };
    }
    if (item.kind === "action") {
      const action = item.action;
      return {
        label: action.label,
        icon: action.icon,
        centerY,
        disabled: action.disabled,
        commit: () =>
          action.menu !== undefined
            ? menuAt(action.menu, y, "top", action.id)
            : action.onPressWithAnchor !== undefined
              ? action.onPressWithAnchor(anchorAt(y, "top"))
              : action.onPress?.(),
      };
    }
    return { label: "", icon: "ellipsis", centerY, disabled: true, commit: () => undefined };
  });

  const navSlots: ScrubSlot[] = navItems.map((item, i) => {
    const y = bottomStart + RAIL_CAPSULE_PAD + i * RAIL_BUTTON;
    const centerY = y + RAIL_BUTTON / 2;
    if (item.kind === "sidebarToggle") {
      return {
        label: sidebarDocked ? t("chrome.hide_sidebar") : t("chrome.show_sidebar"),
        icon: "sidebar",
        centerY,
        commit: onToggleSidebar,
      };
    }
    if (item.kind === "section") {
      const entry = SECTIONS.find((s) => s.id === item.section.id);
      return {
        label: entry ? sectionLabel(entry, t) : item.section.label,
        icon: entry?.icon ?? "folder",
        centerY,
        commit: () => onSection(item.section.id as SectionId),
      };
    }
    return {
      label: t("chrome.sections"),
      icon: activeSection?.icon ?? "folder",
      centerY,
      commit: () => menuAt(sectionMenu, y + RAIL_BUTTON, "bottom", "sections"),
    };
  });

  const secondaryScrub = useVerticalCapsuleScrub({
    slots: secondarySlots,
    restIndex: -1,
    settleToCommitted: false,
    indicatorRef: secondaryIndicatorRef,
    side,
    strip,
    onCallout,
  });

  const topScrub = useVerticalCapsuleScrub({
    slots: topSlots,
    restIndex: -1,
    settleToCommitted: false,
    indicatorRef: topIndicatorRef,
    side,
    strip,
    onCallout,
  });

  const navScrub = useVerticalCapsuleScrub({
    slots: navSlots,
    restIndex: activeNavIndex,
    settleToCommitted: true,
    indicatorRef: navIndicatorRef,
    side,
    strip,
    onCallout,
  });

  const showHoldCallout = (label: string, icon: IconName, centerY: number) => (holding: boolean) => {
    onCallout(holding ? { label, icon, side, inset: strip + 12, anchor: centerY } : null);
  };

  const navDiscColor = css(ink.dark ? rgba(255, 255, 255, 0.16) : palette.accentSoft);
  const secondaryLayoutKey = renderedSecondary.map((item) => (item.kind === "action" ? item.action.id : item.kind)).join("|");
  const topLayoutKey = capsuleItems.map((item) => (item.kind === "action" ? item.action.id : item.kind)).join("|");
  const navLayoutKey = navItems.map((item) => (item.kind === "section" ? item.section.id : item.kind)).join("|");
  const railIconSize = ink.dark ? 27 : 25;
  const indicatorSize = 40;
  const indicatorInset = (RAIL_CAPSULE_W - indicatorSize) / 2;
  const lensRim = ink.dark
    ? "rgba(255, 255, 255, 0.26)"
    : themeMode === "dark"
      ? "rgba(255, 255, 255, 0.16)"
      : "rgba(31, 29, 28, 0.14)";

  const maxTopSpan = Math.max(plan.topHeight, bottomStart - topGroupY - (plan.bottom.length > 0 ? 4 : 0));
  const retainedSecondarySpan = renderedSecondary.length > 0 ? capsuleHeight(renderedSecondary.length) + RAIL_GAP_CLUSTER : 0;
  const topSlotHeight = Math.min(
    maxTopSpan,
    Math.max(
      plan.topHeight,
      (capsuleItems.length > 0
        ? RAIL_DROPLET + RAIL_GAP_CLUSTER + capsuleHeight(capsuleItems.length)
        : RAIL_DROPLET) + retainedSecondarySpan,
    ),
  );
  const maxBottomSpan = Math.max(plan.bottomHeight, bottomEnd - (topGroupY + plan.topHeight) - 4);
  const bottomSlotHeight = Math.min(
    maxBottomSpan,
    navItems.length > 0
      ? capsuleHeight(navItems.length) + RAIL_GAP_SEARCH + RAIL_DROPLET
      : RAIL_DROPLET,
  );
  const bottomSlotTop = bottomEnd - bottomSlotHeight;

  return (
    <View
      layout={{ position: "absolute", top: 0, bottom: 0, left: 0, right: 0 }}
      isUserInteractionEnabled
    >
      <View
        isUserInteractionEnabled={hasBack || secondaryItems.length > 0 || capsuleItems.length > 0}
        layout={{ position: "absolute", top: topGroupY, width: RAIL_CAPSULE_W, height: topSlotHeight, alignItems: "center", ...horizontalPin }}
      >
        <GlassCluster spacing={8} layout={{ width: RAIL_CAPSULE_W, height: topSlotHeight, alignItems: "center" }}>
          <AnimatedPresence
            show={hasBack}
            from="scale"
            preset="snap"
            animateOnMount={false}
            exitMs={140}
            layout={{ position: "absolute", top: 0, left: 0, width: RAIL_CAPSULE_W, height: RAIL_DROPLET, alignItems: "center", justifyContent: "center" }}
          >
            <GlassIconDroplet
              icon="chevron-left"
              iconSize={railIconSize}
              ink={ink}
              onPress={onBack}
              onHoldChange={showHoldCallout(t("chrome.back"), "chevron-left", topGroupY + RAIL_DROPLET / 2)}
            />
          </AnimatedPresence>
          {renderedSecondary.length === 0 ? null : (
            <AnimatedPresence
              show={secondaryItems.length > 0}
              isUserInteractionEnabled={secondaryItems.length > 0}
              from="scaleFromTop"
              preset="snap"
              animateOnMount={railMountedRef.current}
              exitMs={135}
              layout={{ position: "absolute", top: secondaryOffsetY, left: 0, width: RAIL_CAPSULE_W, height: capsuleHeight(renderedSecondary.length), alignItems: "center" }}
            >
              <GlassSurface
                radius={RAIL_CAPSULE_W / 2}
                dark={ink.dark}
                interactive
                layout={{ width: RAIL_CAPSULE_W, height: capsuleHeight(renderedSecondary.length), padding: RAIL_CAPSULE_PAD, alignItems: "center" }}
              >
                {renderedSecondary.length >= 2 ? (
                  <SlidingIndicator
                    ref={secondaryIndicatorRef}
                    index={-1}
                    step={RAIL_BUTTON}
                    axis="y"
                    width={indicatorSize}
                    height={indicatorSize}
                    cornerRadius={indicatorSize / 2}
                    background={navDiscColor}
                    borderColor={lensRim}
                    borderWidth={0.75}
                    insetX={indicatorInset}
                    insetY={indicatorInset}
                    layoutKey={secondaryLayoutKey}
                    liftScale={1.08}
                  />
                ) : null}
                {renderedSecondary.map((item, i) => {
                  const slot = secondarySlots[i];
                  const hovered = secondaryScrub.hoveredIndex === i;
                  if (item.kind === "more") {
                    return (
                      <ChromeButton
                        label={slot?.label ?? t("chrome.video_controls")}
                        key="secondary-more"
                        icon="ellipsis"
                        iconSize={railIconSize}
                        ink={ink}
                        active={hovered}
                        hideActiveDisc={hovered}
                        onPress={() => slot?.commit()}
                        onHoldChange={secondaryScrub.holdHandlers[i]}
                        panGesture={secondaryScrub.pans[i]}
                      />
                    );
                  }
                  if (item.kind !== "action") return null;
                  const action = item.action;
                  return (
                    <View key={action.id} layout={{ width: RAIL_BUTTON, height: RAIL_BUTTON }}>
                      <ChromeButton
                        label={action.label}
                        icon={action.icon}
                        text={action.text}
                        iconSize={railIconSize}
                        ink={ink}
                        active={hovered || action.active}
                        hideActiveDisc={hovered}
                        tint={action.tint}
                        disabled={action.disabled}
                        onPress={() => slot?.commit()}
                        onHoldChange={secondaryScrub.holdHandlers[i]}
                        panGesture={secondaryScrub.pans[i]}
                      />
                    </View>
                  );
                })}
              </GlassSurface>
            </AnimatedPresence>
          )}
          {capsuleItems.length === 0 ? null : (
            <View
              ref={capsulePosRef}
              layout={{ position: "absolute", top: 0, left: 0, width: RAIL_CAPSULE_W, height: capsuleHeight(capsuleItems.length), alignItems: "center" }}
            >
              <GlassSurface
                radius={RAIL_CAPSULE_W / 2}
                dark={ink.dark}
                interactive
                layout={{ width: RAIL_CAPSULE_W, height: capsuleHeight(capsuleItems.length), padding: RAIL_CAPSULE_PAD, alignItems: "center" }}
              >
                {capsuleItems.length >= 2 ? (
                  <SlidingIndicator
                    ref={topIndicatorRef}
                    index={-1}
                    step={RAIL_BUTTON}
                    axis="y"
                    width={indicatorSize}
                    height={indicatorSize}
                    cornerRadius={indicatorSize / 2}
                    background={navDiscColor}
                    borderColor={lensRim}
                    borderWidth={0.75}
                    insetX={indicatorInset}
                    insetY={indicatorInset}
                    layoutKey={topLayoutKey}
                    liftScale={1.08}
                  />
                ) : null}
                {capsuleItems.map((item, i) => {
                  const slot = topSlots[i];
                  const hovered = topScrub.hoveredIndex === i;
                  if (item.kind === "more") {
                    return (
                      <ChromeButton
                        label={slot?.label}
                        key="more"
                        icon="ellipsis"
                        iconSize={railIconSize}
                        ink={ink}
                        active={hovered}
                        hideActiveDisc={hovered}
                        onPress={() => slot?.commit()}
                        onHoldChange={topScrub.holdHandlers[i]}
                        panGesture={topScrub.pans[i]}
                      />
                    );
                  }
                  if (item.kind !== "action") return null;
                  const action = item.action;
                  return (
                    <View key={action.id} layout={{ width: RAIL_BUTTON, height: RAIL_BUTTON }}>
                      <ChromeButton
                        label={action.label}
                        icon={action.icon}
                        text={action.text}
                        iconSize={railIconSize}
                        ink={ink}
                        active={hovered || action.active}
                        hideActiveDisc={hovered || action.id === "favourite"}
                        tint={action.tint}
                        disabled={action.disabled}
                        onPress={() => slot?.commit()}
                        onHoldChange={topScrub.holdHandlers[i]}
                        panGesture={topScrub.pans[i]}
                      />
                      {action.badge ? (
                        <View
                          isUserInteractionEnabled={false}
                          layout={{ position: "absolute", top: 3, right: 3, width: 10, height: 10 }}
                          style={{ cornerRadius: 5, background: css(palette.accent) }}
                        />
                      ) : null}
                    </View>
                  );
                })}
              </GlassSurface>
            </View>
          )}
        </GlassCluster>
      </View>

      <View
        isUserInteractionEnabled={navItems.length > 0 || hasSearch}
        layout={{ position: "absolute", top: bottomSlotTop, width: RAIL_CAPSULE_W, height: bottomSlotHeight, alignItems: "center", ...horizontalPin }}
      >
        <GlassCluster spacing={8} layout={{ width: RAIL_CAPSULE_W, height: bottomSlotHeight, alignItems: "center" }}>
          {navItems.length === 0 ? null : (
            <View
              ref={navPosRef}
              layout={{ position: "absolute", bottom: 0, left: 0, width: RAIL_CAPSULE_W, height: capsuleHeight(navItems.length), alignItems: "center" }}
            >
              <GlassSurface
                radius={RAIL_CAPSULE_W / 2}
                dark={ink.dark}
                interactive
                layout={{ width: RAIL_CAPSULE_W, height: capsuleHeight(navItems.length), padding: RAIL_CAPSULE_PAD, alignItems: "center" }}
              >
                <SlidingIndicator
                  ref={navIndicatorRef}
                  index={activeNavIndex}
                  step={RAIL_BUTTON}
                  axis="y"
                  width={indicatorSize}
                  height={indicatorSize}
                  cornerRadius={indicatorSize / 2}
                  background={navDiscColor}
                  borderColor={lensRim}
                  borderWidth={0.75}
                  insetX={indicatorInset}
                  insetY={indicatorInset}
                  layoutKey={navLayoutKey}
                  liftScale={1.08}
                />
                {navItems.map((item, i) => {
                  const slot = navSlots[i];
                  const hovered = navScrub.hoveredIndex === i;
                  const scrubbingAny = navScrub.hoveredIndex !== -1;
                  if (item.kind === "sidebarToggle") {
                    return (
                      <ChromeButton
                        label={slot?.label}
                        key="toggle"
                        icon="sidebar"
                        iconSize={railIconSize}
                        ink={ink}
                        active={scrubbingAny ? hovered : sidebarDocked}
                        hideActiveDisc
                        onPress={onToggleSidebar}
                        onHoldChange={navScrub.holdHandlers[i]}
                        panGesture={navScrub.pans[i]}
                      />
                    );
                  }
                  if (item.kind === "section") {
                    return (
                      <ChromeButton
                        label={slot?.label}
                        key={item.section.id}
                        icon={SECTIONS.find((entry) => entry.id === item.section.id)?.icon ?? "folder"}
                        iconSize={railIconSize}
                        ink={ink}
                        active={scrubbingAny ? hovered : chrome.activeSection === item.section.id}
                        hideActiveDisc
                        onPress={() => onSection(item.section.id as SectionId)}
                        onHoldChange={navScrub.holdHandlers[i]}
                        panGesture={navScrub.pans[i]}
                      />
                    );
                  }
                  if (item.kind === "sectionMenu") {
                    return (
                      <ChromeButton
                        label={slot?.label}
                        key="sections"
                        icon={activeSection?.icon ?? "folder"}
                        iconSize={railIconSize}
                        ink={ink}
                        active={scrubbingAny ? hovered : activeSection !== undefined}
                        hideActiveDisc
                        onPress={() => slot?.commit()}
                        onHoldChange={navScrub.holdHandlers[i]}
                        panGesture={navScrub.pans[i]}
                      />
                    );
                  }
                  return null;
                })}
              </GlassSurface>
            </View>
          )}
          <AnimatedPresence
            show={hasSearch}
            from="scale"
            preset="snap"
            animateOnMount={false}
            exitMs={140}
            layout={{ position: "absolute", bottom: 0, left: 0, width: RAIL_CAPSULE_W, height: RAIL_DROPLET, alignItems: "center", justifyContent: "center" }}
          >
            <GlassIconDroplet icon="search"
              iconSize={railIconSize}
              ink={ink}
              active={chrome.searchActive === true}
              onPress={onSearch}
              onHoldChange={showHoldCallout(t("nav.search"), "search", bottomEnd - RAIL_DROPLET / 2)}
            />
          </AnimatedPresence>
        </GlassCluster>
      </View>
    </View>
  );
}

export interface SheetRailSegment {
  readonly id: string;
  readonly label: string;
  readonly icon: IconName;
  readonly active: boolean;
  readonly onPress: () => void;
}

/** Liquid Glass sidebar rail rendered inside full-width modal sheets on iPhone Duo. */
export function SheetRail({
  top,
  edge,
  sideInset,
  backIcon,
  dismissLabel,
  onDismiss,
  onApply,
  segments,
}: {
  readonly top: number;
  readonly edge: "left" | "right";
  readonly sideInset: number;
  readonly backIcon: "chevron-left" | "xmark";
  readonly dismissLabel?: string;
  readonly onDismiss: () => void;
  readonly onApply?: () => void;
  readonly segments?: readonly SheetRailSegment[];
}) {
  const t = useT();
  const ink = useInk(false);
  const axis = railAxisInset(sideInset);
  const edgeOffset = Math.round(axis - RAIL_CAPSULE_W / 2);
  const horizontalPin = edge === "right" ? { right: edgeOffset } : { left: edgeOffset };
  return (
    <View
      layout={{
        position: "absolute",
        top,
        width: RAIL_CAPSULE_W,
        alignItems: "center",
        ...horizontalPin,
      }}
    >
      <GlassCluster spacing={10} layout={{ width: RAIL_CAPSULE_W, alignItems: "center" }}>
        <GlassIconDroplet icon={backIcon} label={dismissLabel ?? (backIcon === "chevron-left" ? t("chrome.back") : t("common.cancel"))} iconSize={24} ink={ink} onPress={onDismiss} />
        {onApply ? (
          <>
            <View layout={{ height: RAIL_GAP_CLUSTER }} />
            <GlassIconDroplet icon="check" label={t("common.apply")} iconSize={24} ink={ink} active onPress={onApply} />
          </>
        ) : null}
        {segments && segments.length > 0 ? (
          <>
            <View layout={{ height: RAIL_GAP_CLUSTER }} />
            <GlassSurface
              radius={RAIL_CAPSULE_W / 2}
              interactive
              layout={{
                width: RAIL_CAPSULE_W,
                height: capsuleHeight(segments.length),
                padding: RAIL_CAPSULE_PAD,
                alignItems: "center",
              }}
            >
              {segments.map((seg) => (
                <ChromeButton
                  key={seg.id}
                  label={seg.label}
                  icon={seg.icon}
                  iconSize={22}
                  ink={ink}
                  active={seg.active}
                  onPress={seg.onPress}
                />
              ))}
            </GlassSurface>
          </>
        ) : null}
      </GlassCluster>
    </View>
  );
}
