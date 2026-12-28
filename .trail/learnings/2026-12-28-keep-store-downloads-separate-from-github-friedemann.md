---
title: Keep Store downloads separate from GitHub installers
author: Friedemann
date: 2026-12-28
branch: site/store-downloads
touches:
  - website/src/landing.mjs
  - website/index.html
  - scripts/release_tool.py
  - docs/guides/getting-started.md
---

The Microsoft Store web installer downloads as a Microsoft-signed EXE that installs the Store MSIX. It is independent of the standalone MSI and the GitHub version. Keep the official badge out of data-release rewriting. WinGet can install 9NDL6WX7CZ6B from msstore. An offline download requires Microsoft Entra authentication, even with --skip-license. Never publish the unsigned submission artifact as a signed installer.
