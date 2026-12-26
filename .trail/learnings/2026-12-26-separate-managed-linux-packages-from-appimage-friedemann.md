---
title: Separate managed Linux packages from AppImage updates
author: Friedemann
date: 2026-12-26
branch: verify/v0.1.0
touches:
  - scripts/linux/repositories.sh
  - scripts/linux/package.sh
  - scripts/site_releases.py
  - crates/phoenix-desktop/src/updates/appimage.rs
  - crates/phoenix-desktop/src/updates.rs
---

The APT and Flatpak installations run from /usr/bin and /app/bin. Leave their programs and URL handlers under package manager control. An AppImage mounts a read-only program tree. Verify that APPDIR actually contains this executable before trusting APPIMAGE, revalidate the original file on quit, then atomically replace the outer image. The release tag signs both Linux repositories with the dedicated OpenPGP key. Pages must restore those feeds from the latest release even on unrelated site deploys. Only the public key belongs in source.
