---
title: Desktop updates pin the signed release manifest
author: Friedemann
date: 2026-12-26
branch: feat/desktop-updates
touches:
  - crates/phoenix-desktop/src/updates.rs
  - crates/phoenix-desktop/src/updates/feed.rs
  - crates/phoenix-desktop/src/updates/install.rs
  - scripts/sign_desktop_update.py
  - ".github/workflows/release.yml"
---

Official downloads verify the Ed25519 signature on the exact manifest bytes before choosing a package. The client selects its own release asset name and checks the signed digest again when quitting. Only the tag-only signing job can access the private key. A replacement key needs a transition release that old clients can verify. The Windows installer records its actual directory in the matching registry hive so a portable copy on the same PC stays portable. Preserve the active scope on upgrades and keep any incomplete rollback backup.

The initial asynchronous library open and every later switch replace DesktopState. Move the updater state across in install_library. Otherwise opening a real library discards the timer scheduled in on_setup and a later switch can lose the control for a queued update.
