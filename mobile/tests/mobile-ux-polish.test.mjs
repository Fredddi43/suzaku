import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { createFrameOverlayStore } from "../src/ui/chrome/transient.ts";
import { DEFAULT_STUDIO_PREFS, parseStudioPrefs, serializeStudioPrefs } from "../src/ui/logic.ts";
import { saveVideoPreferences, videoPreferences } from "../src/ui/videoPrefs.ts";
import { VideoSession } from "../src/ui/videoSession.ts";
import { dragAction, landingOffset, pageTranslation, SLIDE_GAP } from "../src/ui/viewerMath.ts";
import { EDGE_WIDTH } from "../src/ui/workspace/drawer.ts";

const readSrc = (rel) => readFileSync(new URL(`../src/${rel}`, import.meta.url), "utf8");
const readSwift = (rel) => readFileSync(new URL(`../Modules/SuzakuNative/ios/${rel}`, import.meta.url), "utf8");

test("viewer keeps HUD hidden across item swipes (photos and videos)", async () => {
  const viewerSrc = readSrc("ui/screens/ViewerScreen.tsx");
  // The [id] page-change useLayoutEffect must NOT force chromeVisible back to true.
  const pageEffect = viewerSrc.match(/useLayoutEffect\(\(\) => \{[\s\S]*?\}, \[id, cancelInteraction, applyPosition\]\);/);
  assert.ok(pageEffect, "viewer page-change layout effect exists");
  assert.doesNotMatch(pageEffect[0], /setChromeVisible\(true\)/);
  assert.match(viewerSrc, /videoOwner\(store as StudioStore, setChromeVisible, chromeVisibleRef\.current\)/);
  assert.match(viewerSrc, /owner\?\.session\.setChromeHidden\(!chromeVisible\)/);

  // VideoSession started while HUD is hidden keeps chrome hidden through mount, playing, and drag-hold.
  const visibility = [];
  const session = new VideoSession(
    { startMs: 0, autoplay: true, muted: true, loop: true, rate: 1 },
    (v) => visibility.push(v),
    () => {},
    false,
  );
  let receive;
  let seq = 0;
  const bridge = {
    async mount(_id, _src, _opts, cb) {
      receive = cb;
      return true;
    },
    async control() {
      return true;
    },
    async unmount() {
      return true;
    },
  };
  await session.start(bridge, async () => ({ url: "file:///clip.mp4", bearerToken: "" }));
  session.screenReader(false);
  receive({ ...session.read().event, seq: ++seq, type: "state", state: "playing", durationMs: 30000, seekable: true });
  session.hold("drag", true);
  session.hold("drag", false);
  assert.deepEqual(visibility, [], "hidden HUD stays hidden when swiping onto or cancelling drag on a video");

  // Explicit user toggle still reveals chrome.
  session.toggle();
  assert.equal(visibility.at(-1), true);
  await session.close();
});

test("viewer swipe right-to-left option reverses swipe math, edge rubber-banding, landing offset, and persists in prefs", () => {
  const size = { width: 400, height: 800, aspect: 1 };
  // LTR (default): swiping left (dx < 0) advances next; swiping right (dx > 0) goes previous.
  assert.equal(dragAction("page", { x: -120, y: 0 }, { x: -400, y: 0 }, size, false), "next");
  assert.equal(dragAction("page", { x: 120, y: 0 }, { x: 400, y: 0 }, size, false), "previous");
  // RTL: swiping right (dx > 0) advances next; swiping left (dx < 0) goes previous.
  assert.equal(dragAction("page", { x: 120, y: 0 }, { x: 400, y: 0 }, size, true), "next");
  assert.equal(dragAction("page", { x: -120, y: 0 }, { x: -400, y: 0 }, size, true), "previous");

  // Edge rubber-banding flips in RTL: at index 0, pulling left (dx < 0) hits the first-item wall; pulling right moves 1:1.
  assert.equal(pageTranslation(100, 0, 5, 400, true), 100);
  assert.ok(Math.abs(pageTranslation(-100, 0, 5, 400, true)) < 100);
  // At last item, pulling right (dx > 0) hits the last-item wall; pulling left moves 1:1.
  assert.equal(pageTranslation(-100, 4, 5, 400, true), -100);
  assert.ok(Math.abs(pageTranslation(100, 4, 5, 400, true)) < 100);

  // Landing offset preserves the exact on-screen position of the incoming neighbour in RTL.
  const stride = 400 + SLIDE_GAP;
  assert.equal(landingOffset(150, 1, 400, true), 150 - stride);
  assert.equal(landingOffset(-150, -1, 400, true), -150 + stride);

  // Preference parsing, serialization, and videoPreferences round-trip.
  assert.equal(DEFAULT_STUDIO_PREFS.viewerSwipeRtl, false);
  const storeMap = new Map();
  const kv = { getString: (k) => storeMap.get(k), set: (k, v) => storeMap.set(k, v) };
  saveVideoPreferences({ viewerSwipeRtl: true }, {}, kv);
  assert.equal(videoPreferences({}, kv).viewerSwipeRtl, true);
  const serialized = serializeStudioPrefs({ ...DEFAULT_STUDIO_PREFS, viewerSwipeRtl: true });
  const parsed = parseStudioPrefs((k) => (k === "studio/prefs/v1" ? serialized : undefined));
  assert.equal(parsed.viewerSwipeRtl, true);

  // Exposed in both Settings and Viewer More menu.
  assert.match(readSrc("ui/screens/ServerScreen.tsx"), /title=(?:"Swipe right to left"|\{t\("settings\.swipe_rtl"\)\})/);
  assert.match(readSrc("ui/screens/ViewerScreen.tsx"), /label:\s*t\("settings\.swipe_rtl"\)/);
});

test("back button, rail clusters, StudioBar, and ContentStage animate smoothly instead of jumping", () => {
  const railSrc = readSrc("ui/chrome/Rail.tsx");
  assert.match(railSrc, /<AnimatedPresence[\s\S]*?show=\{hasBack\}[\s\S]*?<GlassIconDroplet[\s\S]*?icon="chevron-left"/);
  assert.match(railSrc, /<AnimatedPresence[\s\S]*?show=\{hasSearch\}[\s\S]*?<GlassIconDroplet icon="search"/);
  assert.match(railSrc, /runSpring\(view, "move", \(\) => \{\s*view\.setTranslation\(0, capsuleOffsetY, 0\);/);
  assert.match(railSrc, /runSpring\(view, "move", \(\) => \{\s*view\.setTranslation\(0, navOffsetY, 0\);/);

  const topBarSrc = readSrc("ui/chrome/TopBar.tsx");
  assert.match(topBarSrc, /<AnimatedPresence show=\{chrome\.back === true\}/);
  assert.match(topBarSrc, /<CrossFade contentKey=\{chrome\.selecting \? "select" : chrome\.back \? "back" : "sidebar"\}/);

  const motionSrc = readSrc("ui/motion.tsx");
  assert.match(motionSrc, /runSpring\(view, "move", \(\) => \{[\s\S]*?view\.setTranslation\(0, 0, 0\);/);
});

test("overlays dim the entire screen, avoid portal render loops, and close when tapping the sidebar or rail", () => {
  // Behavioral check: repeated set() updates with fresh nodes notify FrameOverlayHost but NEVER
  // re-fire AppFrame presence transitions once active (preventing synchronous render loops).
  const overlayStore = createFrameOverlayStore();
  const hostUpdates = [];
  const presenceUpdates = [];
  const unsubHost = overlayStore.subscribe(() => hostUpdates.push(overlayStore.getSnapshot()));
  const unsubPresence = overlayStore.subscribePresence((hasAny) => presenceUpdates.push(hasAny));

  assert.equal(overlayStore.hasOverlays(), false);
  const node1 = { kind: "picker", tick: 1 };
  const node2 = { kind: "picker", tick: 2 };
  const node3 = { kind: "picker", tick: 3 };
  overlayStore.set(1, node1);
  overlayStore.set(1, node2);
  overlayStore.set(1, node2); // identical ref is a no-op
  overlayStore.set(2, node3);
  assert.equal(overlayStore.hasOverlays(), true);
  assert.deepEqual(presenceUpdates, [true], "presence fires strictly once on 0 -> >0");
  assert.equal(hostUpdates.length, 3, "host updates on each distinct node change");
  assert.equal(overlayStore.getSnapshot().length, 2);

  overlayStore.remove(1);
  assert.deepEqual(presenceUpdates, [true], "removing one of two overlays does not flip presence");
  overlayStore.remove(2);
  assert.deepEqual(presenceUpdates, [true, false], "presence flips false strictly on >0 -> 0");
  assert.equal(overlayStore.hasOverlays(), false);
  assert.equal(overlayStore.getSnapshot().length, 0);
  unsubHost();
  unsubPresence();

  const appFrameSrc = readSrc("ui/chrome/AppFrame.tsx");
  assert.match(appFrameSrc, /FrameOverlayProvider value=\{activeOverlayStore\}/);
  assert.match(appFrameSrc, /<FrameOverlayHost store=\{activeOverlayStore\}/);
  assert.match(appFrameSrc, /const info = useMemo<FrameInfo>/);
  assert.match(appFrameSrc, /<ContentSheet[\s\S]*?windowWidth=\{width\}[\s\S]*?windowHeight=\{height\}/);
  assert.match(appFrameSrc, /<ChromeMenu[\s\S]*?windowWidth=\{width\}[\s\S]*?windowHeight=\{height\}/);
  assert.match(appFrameSrc, /const onToggleSidebar = \(\) => \{[\s\S]*?dismissTransient\(\);/);

  assert.match(readSrc("ui/screens/WallChrome.tsx"), /<FrameOverlayPortal active=\{picker !== null \|\| portalMounted\}>/);
  assert.match(readSrc("ui/screens/ThreadList.tsx"), /<FrameOverlayPortal active=\{show \|\| mounted\}>/);
  assert.match(readSrc("ui/screens/AssistantScreen.tsx"), /<FrameOverlayPortal active>/);
});

test("ToolSheet lists and Sidebar stay flush while scrolling, round cleanly at bottom, and preserve insets.bottom when typing", () => {
  const toolSheetSrc = readSrc("ui/screens/ToolSheet.tsx");
  assert.match(toolSheetSrc, /paddingBottom:\s*keyboard > 0 \? keyboard \+ insets\.bottom : 0/);
  assert.doesNotMatch(toolSheetSrc, /paddingBottom:\s*Math\.max\(keyboard \+ insets\.bottom/);

  const appFrameSrc = readSrc("ui/chrome/AppFrame.tsx");
  assert.match(appFrameSrc, /const keyboardLift = keyboard > 0 \? keyboard \+ insets\.bottom : 0;/);
  assert.match(appFrameSrc, /sidebarPanelHeight = Math\.max\(0, height - insets\.top - \(useGlassPanels \? sidebarInset : 0\) - keyboardLift\)/);
  assert.match(appFrameSrc, /resolvePanelBottomChrome\(\{/);
  assert.match(appFrameSrc, /maskedCorners:\s*cornersForMask\(sidebarChrome\.maskedCorners\)/);
  assert.match(appFrameSrc, /paddingBottom:\s*sidebarChrome\.glassBottomExtension/);
});

test("main screen left-edge swipe tracks touch-down origin inside iOS EdgeDragRecognizer, guards multi-touch, and opens sidebar", () => {
  assert.ok(EDGE_WIDTH >= 32, "edge swipe band is wide enough for comfortable thumb entry");
  const swiftSrc = readSwift("WorkspaceGestures.swift");
  assert.match(swiftSrc, /private var initialTouchPoint: CGPoint\?/);
  assert.match(swiftSrc, /guard let view, state == \.possible, numberOfTouches == 0 else \{ return false \}/);
  assert.match(swiftSrc, /initialTouchPoint = point/);
  assert.match(swiftSrc, /let start = initialTouchPoint \?\?/);
  assert.match(swiftSrc, /otherGestureRecognizer is UIScreenEdgePanGestureRecognizer/);
  const appFrameSrc = readSrc("ui/chrome/AppFrame.tsx");
  assert.match(appFrameSrc, /canEdgeOpenDocked/);
});

test("Viewer and Info expose direct folder jump actions, non-overlapping tag group rows, top-anchored add composers, and balanced sidebar filter spacing", () => {
  const viewerSrc = readSrc("ui/screens/ViewerScreen.tsx");
  // Direct folder action button in Viewer actions when item belongs to resolved folders.
  assert.match(viewerSrc, /id:\s*"folder"/);
  assert.match(viewerSrc, /itemFolders\.length === 1[\s\S]*?jump\.folder\(itemFolders\[0\]!\.id,\s*itemFolders\[0\]!\.name\)/);
  // Jump to folder is promoted to the top of the More overflow menu (ahead of Save to Photos).
  const moreMenu = viewerSrc.slice(viewerSrc.indexOf('id: "more"'));
  const jumpIdx = moreMenu.indexOf('viewerui.jump_to_folder');
  const saveIdx = moreMenu.indexOf('viewer.save_to_photos');
  assert.ok(jumpIdx > 0 && saveIdx > 0 && jumpIdx < saveIdx, "Jump to folder appears at top of Viewer More menu");

  const workspaceSrc = readSrc("ui/screens/WorkspaceScreen.tsx");
  assert.match(workspaceSrc, /intent\.folderId !== folderId \|\| navigation\.getState\(\)\.routes\.length > 1/);

  const infoSrc = readSrc("ui/screens/InfoScreen.tsx");
  // Top summary exposes tappable containing-folder pills without scrolling past tags.
  const summaryStart = infoSrc.indexOf('key="summary"');
  const tagsStart = infoSrc.indexOf('key="tags"');
  assert.ok(summaryStart > 0 && tagsStart > summaryStart);
  assert.match(infoSrc.slice(summaryStart, tagsStart), /jump\.folder\(entry\.id,\s*entry\.name\)/);

  // Add tag / folder / comment inputs open at the top of their section, right under the + Add header.
  const tagsSection = infoSrc.slice(tagsStart, infoSrc.indexOf('key="edit-details"'));
  const addingTagIdx = tagsSection.indexOf("{addingTag ?");
  const groupsIdx = tagsSection.indexOf("{groups.map(");
  assert.ok(addingTagIdx > 0 && groupsIdx > addingTagIdx, "addingTag composer renders above tag list and groups");

  const foldersStart = infoSrc.indexOf('key="folders"');
  const foldersSection = infoSrc.slice(foldersStart, foldersStart + 1200);
  const addingFolderIdx = foldersSection.indexOf("{addingFolder ?");
  const folderChipsIdx = foldersSection.indexOf("{itemFolders.map(");
  assert.ok(addingFolderIdx > 0 && folderChipsIdx > addingFolderIdx, "addingFolder composer renders above folder chips");

  // Grouped tag rows isolate the group label column (bounded flex + gap + lines={2}) so long names cannot overlap chips.
  assert.match(tagsSection, /flexDirection:\s*"row",\s*alignItems:\s*"flex-start",\s*gap:\s*10/);
  assert.match(tagsSection, /width:\s*112,\s*flexShrink:\s*0,\s*minHeight:\s*44/);
  assert.match(tagsSection, /<View layout=\{\{\s*flex:\s*1,\s*minWidth:\s*0\s*\}\}>\s*<Label role="meta" weight=\{600\} lines=\{2\}/);
  assert.match(tagsSection, /flex:\s*1,\s*minWidth:\s*0,\s*flexDirection:\s*"row",\s*flexWrap:\s*"wrap"/);

  // Sidebar folder filter bar has balanced top spacing (12pt) instead of 4pt.
  const sidebarSrc = readSrc("ui/chrome/Sidebar.tsx");
  assert.match(sidebarSrc, /marginHorizontal:\s*12,\s*marginTop:\s*12,\s*justifyContent:\s*"center"[\s\S]{0,160}chrome\.filter_folders/);
});
