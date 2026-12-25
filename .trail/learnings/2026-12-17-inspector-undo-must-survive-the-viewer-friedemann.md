---
title: "Inspector Undo must survive the viewer's dismissal"
author: Friedemann
date: 2026-12-17
branch: t3/mobile-inline-inspector-undo
touches:
  - mobile/src/App.tsx
  - mobile/src/ui/chrome/AppFrame.tsx
  - mobile/src/ui/chrome/ChromeContext.tsx
  - mobile/src/ui/screens/InfoScreen.tsx
  - mobile/src/ui/viewer/inspector.ts
  - mobile/tests/studio-inspector.test.mjs
  - mobile/tests/suzaku-ux-fixes.test.mjs
---

## Decided
Keep the inspector Undo timer above navigation and render the toast only in the focused AppFrame. Stage tag and folder changes as list deltas until Save.
## Tried and ruled out
A toast local to the inspector or its viewer would unmount when Trash returns to the previous screen.
## Watch out
The dock and phone sheet share InspectorForm. A non-viewer sheet should close without popping its owner. Resolve list changes against the latest item so edits received during sync survive Save.
