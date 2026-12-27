---
title: Keep Linux video tools and OCR indexing bounded
author: Friedemann
date: 2026-12-27
branch: batch/search-video
touches:
  - scripts/linux/ffmpeg.sh
  - crates/phoenix-desktop/src/updates/install.rs
  - crates/phoenix-desktop/src/library/ocr_backfill.rs
---

Build both ffmpeg and ffprobe from checksum-verified sources and publish the source bundle alongside the Linux packages. Portable archives use private names to preserve user-installed tools. Upgrade all three helper files together, including the license. A previous desktop updater only understands the three core binaries, so its first update may still use the system tools. OCR needs a cursor over eligible IDs, a shared read connection per pass and fresh lock and metadata checks before saving. Full counts per image become quadratic on large libraries.
