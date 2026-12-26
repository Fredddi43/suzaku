---
title: Install updates from the final Rune quit hook
author: Friedemann
date: 2026-12-26
branch: fix/release-signing-and-update-exit
touches:
  - crates/phoenix-desktop/src/main.rs
  - crates/phoenix-desktop/src/updates.rs
  - crates/phoenix-desktop/src/updates/install.rs
---

Rune normally ends the process from inside App::run on native Quit. Code after run is only a fallback for returning paths. Register final cleanup with rune::fast_exit before starting the app. A window close can hide to the tray and must leave a verified update staged. Test both AppImage and portable clients against a real signed release, compare the installed bytes after Quit and reopen the same library. The portable installer unit test alone does not exercise the event loop.
