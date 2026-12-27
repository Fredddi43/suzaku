---
title: Chrome Clipper needs WebExtension CORS on loopback reads
author: Friedemann
date: 2026-12-27
branch: fix/clipper-local-connection
touches:
  - extensions/browser/README.md
  - extensions/browser/background.js
  - extensions/browser/lib/client.js
  - extensions/browser/lib/i18n.js
  - extensions/browser/lib/suzaku-core.js
  - extensions/browser/manifest.json
  - extensions/browser/popup.js
  - extensions/browser/tests/connection.test.mjs
  - extensions/browser/tests/manifest.test.mjs
  - extensions/browser/tests/suzaku-core.test.mjs
---

## Decided
Bind native fetch to globalThis. Let the daemon answer normal extension CORS requests. On Chromium, keep automatic collection on HTTPS and inject on plain HTTP when the popup opens with activeTab. Remove only the two obsolete loopback grants on upgrade. Use the folders already returned by library info.

## Tried and ruled out
The exclude_matches approach still produced 401. A fresh install alone missed the upgrade problem.

## Watch out
An unbound method receiver threw Illegal invocation. Privileged GETs omitted Origin with LAN sharing enabled. Chromium also derives host access from static content script matches. Node fetch mocks accept the wrong receiver. Test an actual packaged extension against a LAN-enabled local daemon. Test Reload over the previous package as well as a fresh browser profile because Chromium can retain old grants. Browser extension authorization stays enforced by the existing daemon.
