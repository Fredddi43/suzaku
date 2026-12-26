---
title: Check the Mac app bundle and portable updater separately
author: Friedemann
date: 2026-12-26
branch: release/macos-notarization-012
touches:
  - scripts/package_macos.sh
  - scripts/check_macos_dmg.sh
  - ".github/workflows/release.yml"
  - scripts/release_submit_stores.py
---

The Mac desktop download is a DMG containing Suzaku.app and an Applications link. Existing portable installs select suzaku-macos-aarch64.tar.gz by name. Sign its standalone main executable separately because the app signature covers Info.plist. Notarize the bundle and the portable programs together, staple the app, then sign and notarize its DMG. Developer ID Application is separate from Apple Distribution. Test the real signing path with the verify-macos target on main. Only the two GitHub hotfixes 0.1.1 and 0.1.2 preserve all five reviews. New versions follow the store submission paths.
