---
title: Keep Microsoft Store updates and registration inside MSIX
author: Friedemann
date: 2026-12-27
branch: windows/store-msix
touches:
  - scripts/windows/store/AppxManifest.xml
  - scripts/windows/store/build.py
  - scripts/windows/store/submit.py
  - crates/phoenix-desktop/src/updates.rs
  - ".github/workflows/release.yml"
---

Partner Center rejects different bytes with the same package full name, even across uploads in a draft. Keep the last version field at zero and leave room between patch numbers for rebuilds. A packaged app declares suzaku:// and StartupTask in its manifest and receives Store updates. Keep its artifact out of the release-* glob for GitHub downloads. The first submission and IARC answers require Partner Center before the API can clone a live listing.
