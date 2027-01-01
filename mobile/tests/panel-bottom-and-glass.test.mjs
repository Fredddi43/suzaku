// Unit tests for scroll-to-bottom panel rounding/bottom-margin hysteresis (proving zero
// oscillation when bottom margin shrinks viewport height) and unified Liquid Glass surface
// material resolution across all popovers, menus, toasts, and floating overlays.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { DARKROOM, rgba, themeFor, toCss } from "../src/theme.ts";
import { resolveGlassMaterial } from "../src/ui/chrome/glassMaterial.ts";
import {
  PANEL_SCROLL_ENTER_THRESHOLD,
  PANEL_SCROLL_EXIT_BUFFER,
  nextScrollBottomState,
  panelBottomMargin,
  resolvePanelBottomChrome,
  resolveSidebarBottomInset,
  resolveSidebarContentHeight,
  safeBottomPadding,
} from "../src/ui/chrome/panelScrollEdge.ts";
import { resolveStableBottomInset, viewerBottomDockMargin } from "../src/ui/screens/viewerLayout.ts";

const readSrc = (rel) => readFileSync(new URL(`../src/${rel}`, import.meta.url), "utf8");

/* ---------------------------------------------------------------------------------------
 * Scroll-to-bottom hysteresis & zero-oscillation guarantees
 * ------------------------------------------------------------------------------------- */

test("nextScrollBottomState enters at bottom within tolerance and never oscillates when viewport shrinks by bottomMargin", () => {
  for (const bottomMargin of [8, 12, 20, 34]) {
    const flushViewport = 600;
    const contentHeight = 1200;
    const roundedViewport = flushViewport - bottomMargin;

    // Far from bottom: stays false.
    let atBottom = nextScrollBottomState(
      false,
      { scrollY: 0, viewportHeight: flushViewport, contentHeight },
      { bottomMargin },
    );
    assert.equal(atBottom, false);

    // Just outside enter threshold (5pt away): stays false.
    atBottom = nextScrollBottomState(
      false,
      { scrollY: contentHeight - flushViewport - (PANEL_SCROLL_ENTER_THRESHOLD + 1), viewportHeight: flushViewport, contentHeight },
      { bottomMargin },
    );
    assert.equal(atBottom, false);

    // Reach bottom (2pt away <= 4pt): enters true.
    const triggerY = contentHeight - flushViewport - 2;
    atBottom = nextScrollBottomState(
      false,
      { scrollY: triggerY, viewportHeight: flushViewport, contentHeight },
      { bottomMargin },
    );
    assert.equal(atBottom, true, `margin=${bottomMargin}: should enter atBottom at 2pt from bottom`);

    // CRITICAL: Panel immediately shrinks viewportHeight by `bottomMargin` while `scrollY` stays at `triggerY`.
    // Repeated evaluations at the exact same scrollY must NEVER flip back to false!
    for (let tick = 0; tick < 10; tick++) {
      atBottom = nextScrollBottomState(
        atBottom,
        { scrollY: triggerY, viewportHeight: roundedViewport, contentHeight },
        { bottomMargin },
      );
      assert.equal(atBottom, true, `margin=${bottomMargin}: tick ${tick} must not oscillate back to false after shrink`);
    }

    // Rubber-band overscroll past the bottom and bounce back to rest: stays true.
    const newMaxY = contentHeight - roundedViewport;
    atBottom = nextScrollBottomState(
      atBottom,
      { scrollY: newMaxY + 48, viewportHeight: roundedViewport, contentHeight },
      { bottomMargin },
    );
    assert.equal(atBottom, true);
    atBottom = nextScrollBottomState(
      atBottom,
      { scrollY: newMaxY, viewportHeight: roundedViewport, contentHeight },
      { bottomMargin },
    );
    assert.equal(atBottom, true);

    // Scrolling up slightly (within exitBuffer): stays true.
    const slightUpY = newMaxY - (bottomMargin + PANEL_SCROLL_ENTER_THRESHOLD + PANEL_SCROLL_EXIT_BUFFER - 1);
    atBottom = nextScrollBottomState(
      atBottom,
      { scrollY: slightUpY, viewportHeight: roundedViewport, contentHeight },
      { bottomMargin },
    );
    assert.equal(atBottom, true);

    // Deliberately scrolling up past exitThreshold: exits to false.
    const exitY = newMaxY - (bottomMargin + PANEL_SCROLL_ENTER_THRESHOLD + PANEL_SCROLL_EXIT_BUFFER + 2);
    atBottom = nextScrollBottomState(
      atBottom,
      { scrollY: exitY, viewportHeight: roundedViewport, contentHeight },
      { bottomMargin },
    );
    assert.equal(atBottom, false, `margin=${bottomMargin}: should exit atBottom after scrolling past hysteresis threshold`);

    // CRITICAL: Panel immediately grows back to `flushViewport` at the same `exitY`.
    // Must NEVER bounce back to true!
    for (let tick = 0; tick < 10; tick++) {
      atBottom = nextScrollBottomState(
        atBottom,
        { scrollY: exitY, viewportHeight: flushViewport, contentHeight },
        { bottomMargin },
      );
      assert.equal(atBottom, false, `margin=${bottomMargin}: tick ${tick} must not oscillate back to true after grow`);
    }
  }
});

test("nextScrollBottomState handles short non-scrolling content, borderline content, and unmeasured frames", () => {
  // Short content that fits without scrolling immediately reports atBottom = true and stays stable after shrink.
  assert.equal(
    nextScrollBottomState(false, { scrollY: 0, viewportHeight: 500, contentHeight: 320 }, { bottomMargin: 34 }),
    true,
  );
  assert.equal(
    nextScrollBottomState(true, { scrollY: 0, viewportHeight: 466, contentHeight: 320 }, { bottomMargin: 34 }),
    true,
  );

  // Borderline content: fits at flush height (598 <= 600), slightly taller than shrunk height (598 > 566).
  // Must stay true after shrink with zero oscillation!
  const entered = nextScrollBottomState(
    false,
    { scrollY: 0, viewportHeight: 600, contentHeight: 598 },
    { bottomMargin: 34 },
  );
  assert.equal(entered, true);
  const afterShrink = nextScrollBottomState(
    entered,
    { scrollY: 0, viewportHeight: 566, contentHeight: 598 },
    { bottomMargin: 34 },
  );
  assert.equal(afterShrink, true);

  // Unmeasured / invalid dimensions preserve prior state instead of flickering.
  assert.equal(nextScrollBottomState(false, { scrollY: 0, viewportHeight: 0, contentHeight: 0 }), false);
  assert.equal(nextScrollBottomState(true, { scrollY: 0, viewportHeight: 0, contentHeight: 400 }), true);
  assert.equal(nextScrollBottomState(false, { scrollY: Number.NaN, viewportHeight: 500, contentHeight: 500 }), false);
});

test("panelBottomMargin and resolvePanelBottomChrome compute flush vs bottom-rounded geometry cleanly", () => {
  // Clears safe area on notched iPhones / iPads, falls back to baseInset on 0-inset devices, 0 while keyboard is up.
  assert.equal(panelBottomMargin(34, { baseInset: 12 }), 34);
  assert.equal(panelBottomMargin(20, { baseInset: 8 }), 20);
  assert.equal(panelBottomMargin(0, { baseInset: 12 }), 12);
  assert.equal(panelBottomMargin(0, { baseInset: 8 }), 8);
  assert.equal(panelBottomMargin(34, { baseInset: 12, keyboard: 300 }), 0);

  // ContentSheet flush (not at bottom): top-only corners, +28pt LiquidGlassView extension, full height.
  const sheetFlush = resolvePanelBottomChrome({
    baseHeight: 700,
    cornerRadius: 28,
    atBottom: false,
    bottomMargin: 34,
  });
  assert.deepEqual(sheetFlush, {
    roundedBottom: false,
    bottomMargin: 0,
    maskedCorners: ["topLeft", "topRight"],
    glassBottomExtension: 28,
    panelHeight: 700,
  });

  // ContentSheet at bottom: all 4 corners rounded, 0 extension, height reduced cleanly by bottomMargin.
  const sheetRounded = resolvePanelBottomChrome({
    baseHeight: 700,
    cornerRadius: 28,
    atBottom: true,
    bottomMargin: 34,
  });
  assert.deepEqual(sheetRounded, {
    roundedBottom: true,
    bottomMargin: 34,
    maskedCorners: ["topLeft", "topRight", "bottomLeft", "bottomRight"],
    glassBottomExtension: 0,
    panelHeight: 666,
  });

  // Docked inspector / sidebar at bottom: 24pt extension drops to 0 and all four corners round.
  const panelRounded = resolvePanelBottomChrome({
    baseHeight: 780,
    cornerRadius: 24,
    atBottom: true,
    bottomMargin: 20,
  });
  assert.deepEqual(panelRounded, {
    roundedBottom: true,
    bottomMargin: 20,
    maskedCorners: ["topLeft", "topRight", "bottomLeft", "bottomRight"],
    glassBottomExtension: 0,
    panelHeight: 760,
  });

  // Extremely short panel respects minHeight guard and never collapses below it.
  const clamped = resolvePanelBottomChrome({
    baseHeight: 210,
    cornerRadius: 24,
    atBottom: true,
    bottomMargin: 34,
    minHeight: 200,
  });
  assert.equal(clamped.roundedBottom, true);
  assert.equal(clamped.bottomMargin, 10);
  assert.equal(clamped.panelHeight, 200);
});

/* ---------------------------------------------------------------------------------------
 * Unified Liquid Glass surface material resolution
 * ------------------------------------------------------------------------------------- */

test("resolveGlassMaterial resolves native Liquid Glass variants and Reduce Transparency / iOS 18 / Android fallbacks", () => {
  const light = themeFor("light");
  const darkTheme = themeFor("dark");

  // Native iOS 26 sheet variant (light & dark): regular glass with protective translucent tint.
  const lightSheet = resolveGlassMaterial({
    variant: "sheet",
    mode: "light",
    supported: true,
    reduceTransparency: false,
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(lightSheet.useNativeGlass, true);
  assert.equal(lightSheet.effect, "regular");
  assert.equal(lightSheet.colorScheme, "light");
  assert.equal(lightSheet.tintColor, "rgba(250, 250, 252, 0.78)");

  const darkSheet = resolveGlassMaterial({
    variant: "sheet",
    mode: "dark",
    supported: true,
    reduceTransparency: false,
    palettePanel: darkTheme.palette.panel,
    glassFill: darkTheme.glass.fill,
  });
  assert.equal(darkSheet.useNativeGlass, true);
  assert.equal(darkSheet.effect, "regular");
  assert.equal(darkSheet.colorScheme, "dark");
  assert.equal(darkSheet.tintColor, "rgba(24, 24, 27, 0.72)");

  // Darkroom sheet variant (e.g. Viewer ChromeMenu / darkroom toasts): regular glass with protective dark tint.
  const darkroomSheet = resolveGlassMaterial({
    variant: "sheet",
    dark: true,
    mode: "light",
    supported: true,
    reduceTransparency: false,
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(darkroomSheet.useNativeGlass, true);
  assert.equal(darkroomSheet.variant, "sheet");
  assert.equal(darkroomSheet.effect, "regular");
  assert.equal(darkroomSheet.colorScheme, "dark");
  assert.equal(darkroomSheet.tintColor, "rgba(24, 24, 28, 0.76)");

  // Darkroom media variant: clear glass with dark colorScheme & dark tint.
  const media = resolveGlassMaterial({
    dark: true,
    mode: "light",
    supported: true,
    reduceTransparency: false,
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(media.useNativeGlass, true);
  assert.equal(media.variant, "media");
  assert.equal(media.effect, "clear");
  assert.equal(media.colorScheme, "dark");
  assert.equal(media.tintColor, "rgba(14, 14, 18, 0.38)");

  // Explicit `solid: true` (e.g. SolidControls inside a glass panel) forces opaque fallback even when supported.
  const solidSheet = resolveGlassMaterial({
    variant: "sheet",
    mode: "light",
    supported: true,
    reduceTransparency: false,
    solid: true,
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(solidSheet.useNativeGlass, false);
  assert.equal(solidSheet.fallbackBackground, toCss(light.palette.panel));

  const solidDarkSheet = resolveGlassMaterial({
    variant: "sheet",
    dark: true,
    mode: "light",
    supported: true,
    reduceTransparency: false,
    solid: true,
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(solidDarkSheet.useNativeGlass, false);
  assert.equal(solidDarkSheet.fallbackBackground, toCss(DARKROOM.canvas));

  // Nav variant (default light): untinted native regular glass.
  const nav = resolveGlassMaterial({
    mode: "light",
    supported: true,
    reduceTransparency: false,
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(nav.useNativeGlass, true);
  assert.equal(nav.variant, "nav");
  assert.equal(nav.tintColor, undefined);

  // Reduce Transparency always disables native glass and uses solid opaque palette panel (or opaque accent tint).
  const reducedLight = resolveGlassMaterial({
    variant: "sheet",
    mode: "light",
    supported: true,
    reduceTransparency: true,
    tint: rgba(20, 80, 200, 0.2), // translucent tint ignored under Reduce Transparency
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(reducedLight.useNativeGlass, false);
  assert.equal(reducedLight.fallbackBackground, toCss(light.palette.panel));

  const reducedOpaqueAccent = resolveGlassMaterial({
    variant: "nav",
    mode: "light",
    supported: true,
    reduceTransparency: true,
    tint: rgba(20, 80, 200, 1), // fully opaque tint preserved
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(reducedOpaqueAccent.useNativeGlass, false);
  assert.equal(reducedOpaqueAccent.fallbackBackground, toCss(rgba(20, 80, 200, 1)));

  const reducedDark = resolveGlassMaterial({
    dark: true,
    mode: "light",
    supported: true,
    reduceTransparency: true,
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(reducedDark.useNativeGlass, false);
  assert.equal(reducedDark.fallbackBackground, toCss(DARKROOM.canvas));

  // iOS 18 / Android (!supported) uses frosted glass.fill for nav and elevated panel for sheet.
  const legacyNav = resolveGlassMaterial({
    variant: "nav",
    mode: "light",
    supported: false,
    reduceTransparency: false,
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(legacyNav.useNativeGlass, false);
  assert.equal(legacyNav.fallbackBackground, toCss(light.glass.fill));

  const legacyDark = resolveGlassMaterial({
    dark: true,
    mode: "light",
    supported: false,
    reduceTransparency: false,
    palettePanel: light.palette.panel,
    glassFill: light.glass.fill,
  });
  assert.equal(legacyDark.useNativeGlass, false);
  assert.equal(legacyDark.fallbackBackground, toCss(DARKROOM.controls));
});

/* ---------------------------------------------------------------------------------------
 * Structural verification: scroll-edge wiring + consistent Liquid Glass across overlays
 * ------------------------------------------------------------------------------------- */

test("all panel hosts and scrollable panel screens wire PanelScrollEdge cleanly", () => {
  const contentSheet = readSrc("ui/chrome/ContentSheet.tsx");
  assert.match(contentSheet, /PanelScrollEdgeProvider/);
  assert.match(contentSheet, /resolvePanelBottomChrome/);
  assert.match(contentSheet, /usePanelBottomTransition/);

  const appFrame = readSrc("ui/chrome/AppFrame.tsx");
  assert.match(appFrame, /PanelScrollEdgeProvider/);
  assert.match(appFrame, /GlassPanelShell/);
  assert.match(appFrame, /sidebarAtBottom/);
  assert.match(appFrame, /inspectorAtBottom/);

  assert.match(readSrc("ui/screens/InfoScreen.tsx"), /usePanelScrollViewEdge/);
  assert.match(readSrc("ui/screens/DisplayOptionsSheet.tsx"), /usePanelScrollViewEdge/);
  assert.match(readSrc("ui/screens/TagFilterSheet.tsx"), /usePanelListEdge/);
  assert.match(readSrc("ui/chrome/Sidebar.tsx"), /usePanelListEdge\(listContentHeight, undefined, folderHeight\)/);

  // PanelScrollEdge syncs host resets, evaluates synchronously in useLayoutEffect, and reads channelRef on unmount.
  const edgeHooks = readSrc("ui/chrome/PanelScrollEdge.tsx");
  assert.match(edgeHooks, /if \(prevChannelAtBottom\.current !== channelAtBottom\)/);
  assert.match(edgeHooks, /const run = \(\) => evaluate\(lastScrollY\.current\);\s*run\(\);/);
  assert.match(edgeHooks, /useEffect\(\(\) => \(\) => \{\s*const ch = channelRef\.current;/);
  assert.match(edgeHooks, /if \(!Object\.is\(prevResetKey\.current, resetKey\)\) \{\s*prevResetKey\.current = resetKey;\s*lastScrollY\.current = 0;/);

  // InfoScreen cleans up missingItem bottom state and avoids glass-inside-glass for its toast.
  const infoSrc = readSrc("ui/screens/InfoScreen.tsx");
  assert.match(infoSrc, /useToast\(\{ solid: glassDocked, dark: false \}\)/);
  assert.match(infoSrc, /panelEdge\.reportAtBottom\(true\);\s*return \(\) => \{\s*panelEdge\.reportAtBottom\(false\);/);
});

test("all popovers, menus, callouts, toasts, and floating overlays use Liquid Glass without glass-inside-glass", () => {
  // GlassSheetCard defaults to variant="sheet", respects SolidControls + solid prop, and toasts follow AppFrame tone.
  const kit = readSrc("ui/kit.tsx");
  assert.match(kit, /export function GlassSheetCard[\s\S]*?variant = "sheet"[\s\S]*?solid = false[\s\S]*?useContext\(SolidControls\)[\s\S]*?resolveGlassMaterial[\s\S]*?<LiquidGlassView/);
  assert.match(kit, /function ToastOverlay[\s\S]*?useFrameTone\(\)[\s\S]*?<GlassSheetCard/);
  assert.match(kit, /function UndoToastOverlay[\s\S]*?useFrameTone\(\)[\s\S]*?<GlassSheetCard/);
  assert.match(kit, /export function useToast\(options\?: ToastOptions\)[\s\S]*?<ToastOverlay/);
  assert.match(kit, /export function useUndoToast\([\s\S]*?options\?: ToastOptions[\s\S]*?<UndoToastOverlay/);

  // Glass panels wrap their subtree in SolidControls to forbid nested LiquidGlassView, and AppFrame provides FrameToneProvider.
  assert.match(readSrc("ui/chrome/AppFrame.tsx"), /<FrameToneProvider value=\{chrome\.tone\}>/);
  assert.match(readSrc("ui/chrome/PanelScrollEdge.tsx"), /<SolidControls value=\{true\}>\{children\}<\/SolidControls>/);
  assert.match(readSrc("ui/chrome/ContentSheet.tsx"), /<SolidControls value=\{true\}>\{children\}<\/SolidControls>/);

  // ChromeCallout uses GlassSurface and GlassSurface forwards material.effect + material.colorScheme directly.
  const glass = readSrc("ui/chrome/ChromeGlass.tsx");
  assert.match(glass, /effect=\{material\.effect\}/);
  assert.match(glass, /colorScheme=\{material\.colorScheme\}/);
  const calloutSection = glass.slice(glass.indexOf("export function ChromeCallout"));
  assert.match(calloutSection, /<GlassSurface/);

  // Peek uses GlassSurface variant="sheet".
  const peek = readSrc("ui/screens/Peek.tsx");
  assert.match(peek, /<GlassSurface variant="sheet" radius=\{24\}/);

  // FilterPickerPopover uses GlassSurface variant="sheet".
  const wallChrome = readSrc("ui/screens/WallChrome.tsx");
  assert.match(wallChrome, /<GlassSurface variant="sheet" radius=\{22\}/);

  // ThreadSheet uses GlassSurface variant="sheet" and embeds SearchField so there is no glass inside glass.
  const threadList = readSrc("ui/screens/ThreadList.tsx");
  assert.match(threadList, /<GlassSurface[\s\S]*?variant="sheet"[\s\S]*?radius=\{26\}/);
  assert.match(threadList, /<SearchField embedded=\{inGlassSheet\}/);

  // Assistant ActionSheet uses GlassSurface variant="sheet".
  const assistant = readSrc("ui/screens/AssistantScreen.tsx");
  const actionSheet = assistant.slice(assistant.indexOf("function ActionSheet"), assistant.indexOf("const EMPTY_ASSISTANT_ACTIONS"));
  assert.match(actionSheet, /<GlassSurface variant="sheet" radius=\{22\}/);

  // LibraryScreen floating pagination/retry pills, WorkspaceScreen import error card, and ImageTools darkroom bars use GlassSurface.
  assert.match(readSrc("ui/screens/LibraryScreen.tsx"), /<GlassSurface variant="nav" radius=\{22\}/);
  assert.match(readSrc("ui/screens/WorkspaceScreen.tsx"), /<GlassSurface variant="sheet" radius=\{20\}/);
  assert.match(readSrc("ui/screens/ImageTools.tsx"), /<GlassSurface[\s\S]*?dark[\s\S]*?variant="media"/);
});

test("Android bottom navigation bar clearance for Sidebar, Viewer bottom dock, sheets, and toolbars preserves iOS geometry", () => {
  // Non-glass Sidebar subtracts topInset + keyboardLift so paddingTop: insets.top never clips the footer.
  assert.equal(
    resolveSidebarContentHeight({
      windowHeight: 914,
      topInset: 49,
      keyboardLift: 0,
      useGlassPanels: false,
      glassPanelHeight: 857,
    }),
    865,
  );
  assert.equal(
    resolveSidebarContentHeight({
      windowHeight: 914,
      topInset: 49,
      keyboardLift: 320,
      useGlassPanels: false,
      glassPanelHeight: 537,
    }),
    545,
  );
  // Glass Sidebar forwards the resolved Liquid Glass panel height directly.
  assert.equal(
    resolveSidebarContentHeight({
      windowHeight: 914,
      topInset: 59,
      keyboardLift: 0,
      useGlassPanels: true,
      glassPanelHeight: 813,
    }),
    813,
  );
  // Guards non-finite and excessive insets without going negative.
  assert.equal(
    resolveSidebarContentHeight({
      windowHeight: 200,
      topInset: 250,
      keyboardLift: 0,
      useGlassPanels: false,
      glassPanelHeight: 0,
    }),
    0,
  );

  // Sidebar footer inset: Android clears 3-button (48dp) and gestural (24dp) nav bars with +8dp margin;
  // iOS preserves its home-indicator tuck (insets.bottom - 14).
  assert.equal(resolveSidebarBottomInset(48, false), 56);
  assert.equal(resolveSidebarBottomInset(24, false), 32);
  assert.equal(resolveSidebarBottomInset(0, false), 8);
  assert.equal(resolveSidebarBottomInset(-4, false), 8);
  assert.equal(resolveSidebarBottomInset(Number.NaN, false), 8);
  assert.equal(resolveSidebarBottomInset(34, true), 20);
  assert.equal(resolveSidebarBottomInset(20, true), 8);
  assert.equal(resolveSidebarBottomInset(0, true), 8);

  // Viewer floating bottom menu bar / VideoTransport: Android clears 3-button and gestural nav bars
  // with +12dp margin monotonically; iOS preserves its home-indicator tuck (insets.bottom - 4).
  assert.equal(viewerBottomDockMargin(48, false), 60);
  assert.equal(viewerBottomDockMargin(24, false), 36);
  assert.equal(viewerBottomDockMargin(4, false), 16);
  assert.equal(viewerBottomDockMargin(2, false), 16);
  assert.equal(viewerBottomDockMargin(1, false), 16);
  assert.equal(viewerBottomDockMargin(0, false), 16);
  assert.equal(viewerBottomDockMargin(Number.NaN, false), 16);
  assert.equal(viewerBottomDockMargin(34, true), 30);
  assert.equal(viewerBottomDockMargin(18, true), 16);
  assert.equal(viewerBottomDockMargin(0, true), 16);

  // Viewer bottom inset latching prevents vertical jump while Android systemBars() fade out/in,
  // updates live when switching nav modes, and honors 0 in immersive videoFullscreen.
  assert.equal(resolveStableBottomInset({ liveBottom: 48, latchedBottom: 24, videoFullscreen: false }), 48);
  assert.equal(resolveStableBottomInset({ liveBottom: 24, latchedBottom: 48, videoFullscreen: false }), 24);
  assert.equal(resolveStableBottomInset({ liveBottom: 0, latchedBottom: 48, videoFullscreen: false }), 48);
  assert.equal(resolveStableBottomInset({ liveBottom: 0, latchedBottom: 48, videoFullscreen: true }), 0);
  assert.equal(resolveStableBottomInset({ liveBottom: 0, latchedBottom: 0, videoFullscreen: false }), 0);
  assert.equal(resolveStableBottomInset({ liveBottom: Number.NaN, latchedBottom: Number.NaN, videoFullscreen: false }), 0);

  // Bottom-anchored footers, toolbars, and panels add baseInset on Android and preserve max() on iOS.
  assert.equal(safeBottomPadding(48, 12, false), 60);
  assert.equal(safeBottomPadding(24, 10, false), 34);
  assert.equal(safeBottomPadding(0, 12, false), 12);
  assert.equal(safeBottomPadding(34, 12, true), 34);
  assert.equal(safeBottomPadding(0, 12, true), 12);
  assert.equal(panelBottomMargin(48, { baseInset: 12, isIos: false }), 60);
  assert.equal(panelBottomMargin(24, { baseInset: 12, isIos: false }), 36);
  assert.equal(panelBottomMargin(0, { baseInset: 12, isIos: false }), 12);
  assert.equal(panelBottomMargin(48, { baseInset: Number.NaN, isIos: false }), 58);
  assert.equal(panelBottomMargin(48, { baseInset: 12, keyboard: 280, isIos: false }), 0);

  // Source wiring checks across AppFrame, ViewerScreen, ContentSheet, ToolSheet, ImageTools, CompareScreen, BoardsScreen, FoldersScreen.
  const appFrameSrc = readSrc("ui/chrome/AppFrame.tsx");
  assert.match(appFrameSrc, /resolveSidebarBottomInset\(insets\.bottom,\s*isIos\)/);
  assert.match(appFrameSrc, /height=\{resolveSidebarContentHeight\(\{/);
  assert.doesNotMatch(appFrameSrc, /insets\.bottom\s*-\s*14/);

  const viewerSrc = readSrc("ui/screens/ViewerScreen.tsx");
  assert.match(viewerSrc, /viewerBottomDockMargin\(frame\.insets\.bottom,\s*Platform\.OS === "ios"\)/);
  assert.match(viewerSrc, /resolveStableBottomInset\(\{/);
  assert.match(viewerSrc, /viewerBottomDockMargin\(stableBottomInset,\s*Platform\.OS === "ios"\)/);
  assert.doesNotMatch(viewerSrc, /insets\.bottom\s*-\s*4/);

  const contentSheetSrc = readSrc("ui/chrome/ContentSheet.tsx");
  assert.match(contentSheetSrc, /panelBottomMargin\(insets\.bottom,\s*\{\s*baseInset:\s*12,\s*keyboard,\s*isIos:\s*Platform\.OS === "ios"\s*\}\)/);
  assert.match(contentSheetSrc, /atBottom:\s*useGlassSheet && keyboard === 0 && atBottom/);
  assert.match(readSrc("ui/screens/ToolSheet.tsx"), /safeBottomPadding\(insets\.bottom,\s*10,\s*Platform\.OS === "ios"\)/);
  assert.match(readSrc("ui/screens/ImageTools.tsx"), /safeBottomPadding\(insets\.bottom,\s*12,\s*Platform\.OS === "ios"\)/);
  assert.match(readSrc("ui/screens/CompareScreen.tsx"), /safeBottomPadding\(insets\.bottom,\s*8,\s*Platform\.OS === "ios"\)/);

  // BoardsScreen and FoldersScreen preserve safeBottom when keyboard > 0 (useKeyboardInset excludes insets.bottom).
  const boardsSrc = readSrc("ui/screens/BoardsScreen.tsx");
  assert.doesNotMatch(boardsSrc, /Math\.max\(frame\.scrollBottom,\s*keyboard\)/);
  assert.match(boardsSrc, /keyboard > 0 \? keyboard \+ frame\.metrics\.safeBottom : frame\.scrollBottom/);
  const foldersSrc = readSrc("ui/screens/FoldersScreen.tsx");
  assert.doesNotMatch(foldersSrc, /Math\.max\(frame\.scrollBottom,\s*keyboard\)/);
  assert.doesNotMatch(foldersSrc, /paddingBottom:\s*keyboard\s*\?\s*keyboard\s*:\s*0/);
  assert.match(foldersSrc, /keyboard > 0 \? keyboard \+ frame\.metrics\.safeBottom : frame\.scrollBottom/);
});
