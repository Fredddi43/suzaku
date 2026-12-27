---
title: Preserve focus and live browser shortcuts in Clipper
author: Friedemann
date: 2026-12-27
branch: t3/review-batch-stitch-prs
touches:
  - extensions/browser/README.md
  - extensions/browser/background.js
  - extensions/browser/content.js
  - extensions/browser/lib/i18n.js
  - extensions/browser/lib/popup-a11y.js
  - extensions/browser/lib/suzaku-core.js
  - extensions/browser/lib/theme-tokens.js
  - extensions/browser/lib/webext.js
  - extensions/browser/manifest.json
  - extensions/browser/popup.css
---

## Decided
Keep shortcut buttons mounted while changing their localized labels, recording state and current browser bindings. Firefox can update and reset screenshot commands. Bookmark and batch shortcuts use in-page settings, so preserve any native overrides for those two commands.

## Tried and ruled out
Rebuilding the rows on each render loses keyboard focus. Manifest suggestions can differ from commands.getAll(). A fresh headless Chromium profile reported empty screenshot bindings, so the popup shows the localized unassigned label.

## Watch out
Load lib/theme-tokens.js before content.js in both the manifest and programmatic injection. The popup needs tokens.css before popup.css and the Safari sync list must include the stylesheet. Use --accent-text for focus rings. The old --accent token is gone.
