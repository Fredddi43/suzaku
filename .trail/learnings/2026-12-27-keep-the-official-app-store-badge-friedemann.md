---
title: Keep the official App Store badge intact
author: Friedemann
date: 2026-12-27
branch: site/official-app-store-badge
touches:
  - website/assets/install/download-app-store.svg
  - website/src/landing.mjs
  - website/index.html
  - README.md
---

Apple supplies the complete badge at https://developer.apple.com/assets/elements/badges/download-on-the-app-store.svg. Use the image directly wherever the link opens the App Store. On iPhone and iPad the page moves the hero badge into the primary position so it appears once in the hero. Keep the Windows signing notice once per page with its checksum link. Package labels, alternative text and suggested download details should describe the download.
