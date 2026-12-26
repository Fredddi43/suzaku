---
title: Keep the AppImage keyboard libraries together
author: Friedemann
date: 2026-12-26
branch: verify/v0.1.0
touches:
  - scripts/linux/AppRun
  - scripts/linux/build.sh
  - scripts/linux/package.sh
---

Ubuntu 22.04 provides libxkbcommon 1.4, which drops newer Compose sequences on Ubuntu 26.04. Mixing the old X11 adapter with the host's 1.13 parser crashed on startup. Build both from a single pinned source in the glibc 2.35 container and load them from the same directory. Tested the AppImage under X11 on both Ubuntu versions, including a host without the X11 adapter.
