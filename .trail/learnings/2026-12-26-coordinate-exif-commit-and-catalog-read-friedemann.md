---
title: Coordinate EXIF commit and catalog read rounds
author: Friedemann
date: 2026-12-26
branch: test/coordinate-exif-reader
touches:
  - "crates/phoenix-desktop/src/library/exif_backfill.rs#concurrent_exif_commits_never_trigger_foreign_commit_or_drop_catalog"
---

A fast writer could complete all 80 EXIF commits and set the stop flag before the catalog reader was scheduled. This caused zero reads on macOS CI and in 3 of 360 local runs under CPU contention. Use a zero-capacity channel so the two threads start each round together and every write gets a read. Keep the assertions for foreign commits, rebuilds, holds and catalog freshness. A sleep or a start-only barrier would still leave scheduling to chance.
