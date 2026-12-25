import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import {
  rubberBand,
  clampScrubOffset,
  scrubSlotIndex,
  shouldCommitDrag,
  isDominantAxis,
  siblingStep,
} from "../src/ui/chrome/gestures.ts";

const __dir = dirname(fileURLToPath(import.meta.url));
const readSrc = (rel) => readFileSync(join(__dir, "..", "src", rel), "utf8");

test("rubberBand is odd-symmetric, smooth, and asymptotically bounded by limit", () => {
  assert.equal(rubberBand(0, 40), 0);
  assert.equal(rubberBand(20, 0), 0);
  const pos = rubberBand(25, 40, 0.25);
  const neg = rubberBand(-25, 40, 0.25);
  assert.ok(pos > 0 && pos < 25, `expected damped positive output, got ${pos}`);
  assert.equal(pos, -neg);
  // Even a huge overscroll stays strictly below limit.
  assert.ok(rubberBand(10_000, 40, 0.25) < 40);
  assert.ok(rubberBand(10_000, 40, 0.25) > 39);
});

test("clampScrubOffset tracks 1:1 inside bounds and rubber-bands past both ends", () => {
  assert.equal(clampScrubOffset(0, 88), 0);
  assert.equal(clampScrubOffset(44, 88), 44);
  assert.equal(clampScrubOffset(88, 88), 88);
  const before = clampScrubOffset(-40, 88, 16);
  assert.ok(before < 0 && before > -16, `expected rubber-band before start, got ${before}`);
  const after = clampScrubOffset(128, 88, 16);
  assert.ok(after > 88 && after < 104, `expected rubber-band past end, got ${after}`);
});

test("scrubSlotIndex resolves exact slot while dragging and honours release flick velocity", () => {
  assert.equal(scrubSlotIndex(0, 44, 3), 0);
  assert.equal(scrubSlotIndex(21, 44, 3), 0);
  assert.equal(scrubSlotIndex(23, 44, 3), 1);
  assert.equal(scrubSlotIndex(88, 44, 3), 2);
  // Clamps past ends.
  assert.equal(scrubSlotIndex(-100, 44, 3), 0);
  assert.equal(scrubSlotIndex(500, 44, 3), 2);
  // Fast flick downward from near slot 0 nudges cleanly to slot 1.
  assert.equal(scrubSlotIndex(12, 44, 3, 500), 1);
  // Fast flick upward from near slot 2 nudges cleanly to slot 1.
  assert.equal(scrubSlotIndex(76, 44, 3, -500), 1);
});

test("shouldCommitDrag supports both distance threshold and velocity flicks", () => {
  // Distance > 30% commits even at 0 velocity.
  assert.equal(shouldCommitDrag(100, 0, 300), true);
  // Small slow drag does not commit.
  assert.equal(shouldCommitDrag(40, 120, 300), false);
  // Fast flick past minFlickDistance commits immediately.
  assert.equal(shouldCommitDrag(24, 650, 300), true);
  // Tiny micro-jitter with high velocity does not misfire.
  assert.equal(shouldCommitDrag(4, 900, 300), false);
});

test("isDominantAxis cleanly separates horizontal sidebar/tab drags from vertical scrolling", () => {
  assert.equal(isDominantAxis(0, 0, "x"), false);
  assert.equal(isDominantAxis(300, 80, "x", 1.25), true);
  assert.equal(isDominantAxis(100, 260, "x", 1.25), false);
  assert.equal(isDominantAxis(40, 260, "y", 1.15), true);
  assert.equal(isDominantAxis(260, 40, "y", 1.15), false);
});

test("folder paging leaves the first right swipe to navigation and vertical drags to scrolling", () => {
  assert.equal(siblingStep(0, 3, 280, 12), 0);
  assert.equal(siblingStep(0, 3, -280, 12), 1);
  assert.equal(siblingStep(1, 3, 180, 12), -1);
  assert.equal(siblingStep(2, 3, -280, 12), 0);
  assert.equal(siblingStep(1, 3, -280, 310), 0);
  assert.equal(siblingStep(-1, 3, -280, 0), 0);
  assert.equal(siblingStep(3, 2, 280, 0), 0);
});

test("Duo Rail supports both vertical capsule scrubbing and long-press label callouts", () => {
  const rail = readSrc("ui/chrome/Rail.tsx");
  assert.match(rail, /PanGestureRecognizer/);
  assert.match(rail, /useVerticalCapsuleScrub/);
  assert.match(rail, /onCallout/);
  assert.match(rail, /showHoldCallout\(t\("chrome\.back"\)/);
  assert.match(rail, /showHoldCallout\(t\("nav\.search"\)/);
  assert.match(rail, /sidebarDocked \? t\("chrome\.hide_sidebar"\) : t\("chrome\.show_sidebar"\)/);
  assert.match(rail, /layoutKey=\{navLayoutKey\}/);
  const motion = readSrc("ui/motion.tsx");
  assert.match(motion, /\[index, step, axis, layoutKey\]/);
});

test("AppFrame uses a host-bound edge recognizer, a separate close pan and floating callouts", () => {
  const frame = readSrc("ui/chrome/AppFrame.tsx");
  const drawer = readSrc("ui/workspace/useDrawer.ts");
  assert.match(frame, /ref=\{drawer.host\}/);
  assert.match(frame, /gestureRecognizers=\{drawer.closeGestures\}/);
  assert.match(drawer, /setEdgeDrag\(view, "left", EDGE_WIDTH, drag\)/);
  assert.match(drawer, /setBackHandler\(view,/);
  assert.doesNotMatch(frame, /contentBackGestures|TabDock/);
  assert.doesNotMatch(frame, /EDGE_SWIPE_W/);
  assert.match(frame, /<ChromeCallout/);
  const glass = readSrc("ui/chrome/ChromeGlass.tsx");
  assert.match(glass, /LongPressGestureRecognizer/);
  assert.match(glass, /minimumPressDuration = 0\.20/);
  assert.match(glass, /allowableMovement = 24/);
  assert.match(glass, /presser\.shouldRecognizeSimultaneouslyWith = \(_self, other\) => other === pan/);
  const rail = readSrc("ui/chrome/Rail.tsx");
  assert.match(rail, /holdHandlers/);
  assert.match(rail, /panActiveRef/);
  const motion = readSrc("ui/motion.tsx");
  assert.match(motion, /posRef/);
  assert.match(motion, /pillRef/);
  const sysUi = readFileSync(join(__dir, "..", "Modules/SuzakuNative/ios/SystemUIController.swift"), "utf8");
  assert.doesNotMatch(sysUi, /installGestureCoordination/);
  assert.doesNotMatch(sysUi, /shouldRecognizeSimultaneouslyWith/);
});

test("Duo rail keeps scrubbing and ContentSheet scopes drag-to-dismiss to grabber and header", () => {
  const rail = readSrc("ui/chrome/Rail.tsx");
  assert.match(rail, /PanGestureRecognizer/);
  assert.match(rail, /scrubSlotIndex/);
  assert.match(rail, /clampScrubOffset/);
  const sheet = readSrc("ui/chrome/ContentSheet.tsx");
  assert.match(sheet, /from="sheet"/);
  assert.match(sheet, /travel=\{sheetHeight\}/);
  assert.match(sheet, /scrimRef/);
  assert.match(sheet, /shouldCommitDrag/);
  assert.match(sheet, /rubberBand/);
  assert.match(sheet, /export function useSheetDragGestures/);
  assert.match(sheet, /gestureRecognizers=\{grabberGestures\}/);
  assert.doesNotMatch(sheet, /gestureRecognizers=\{cardGestures\}/);
  for (const screen of ["ui/screens/DisplayOptionsSheet.tsx", "ui/screens/TagFilterSheet.tsx", "ui/screens/InfoScreen.tsx"]) {
    assert.match(readSrc(screen), /useSheetDragGestures/);
  }
});

test("Sidebar stays memoized and browsable navigation stays inside one persistent AppFrame", () => {
  const sidebar = readSrc("ui/chrome/Sidebar.tsx");
  assert.match(sidebar, /export const Sidebar = memo\(function Sidebar/);
  assert.match(sidebar, /activeFolderId: string \| null/);
  assert.match(sidebar, /new ListDataSource<Rows>/);
  const frame = readSrc("ui/chrome/AppFrame.tsx");
  assert.match(frame, /openWorkspaceSearch/);
  assert.match(frame, /openWorkspaceLibrary/);
  assert.doesNotMatch(frame, /navigation\.navigate\("Search"\)|navigation\.navigate\("LibraryHub"\)/);
  const folders = readSrc("ui/screens/FoldersScreen.tsx");
  assert.match(folders, /openWorkspacePreset\(preset\)/);
  const motion = readSrc("ui/motion.tsx");
  assert.match(motion, /export function ContentStage/);
  assert.match(motion, /if \(currentKind === "peer" \|\| reduceMotionCached\)/);
  assert.match(motion, /\}, \[transitionKey\]\);/);
  const assistant = readSrc("ui/screens/AssistantScreen.tsx");
  assert.match(assistant, /openWorkspaceLibrary/);
  assert.doesNotMatch(assistant, /navigate\("LibraryHub"\)/);
});
