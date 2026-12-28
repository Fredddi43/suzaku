---
title: Store badges lead downloads and match published extensions
author: Friedemann
date: 2026-12-28
branch: site/primary-store-badges
touches:
  - website/index.html
  - website/styles.css
  - website/tests/installers.test.mjs
  - README.md
  - extensions/browser/README.md
---

Keep official store badges before standalone files and outside the 184px cap for package badges. The Microsoft Store button downloads the signed web installer. Preserve direct file links as secondary choices. Safari on iPhone and iPad ships inside Suzaku, while macOS Safari has a separate listing and approval. Only link verified live listings. Microsoft publishes its unmodified English Edge badge in the MicrosoftEdge-Extensions assets ZIP and requires a clickable direct Add-ons link with no animation.
