---
title: WinGet and Scoop must track the final Windows bytes
author: Friedemann
date: 2026-12-26
branch: release/windows-package-managers
touches:
  - scripts/windows_manifests.py
  - scripts/windows/test-managers.ps1
  - ".github/workflows/release.yml"
  - crates/phoenix-desktop/src/updates.rs
---

WiX assigns the MSI a new product code on every build. Read it from the final MSI, keep its upgrade family stable and use the post-signing digests in both package managers. WinGet has separate machine and user entries with the same URL. Only the user entry sets MSIINSTALLPERUSER=1. Scoop extracts the portable ZIP and records its own installation next to the programs. Defer updates to Scoop when both receipts exist so the app cannot replace files in an older version directory. The manual verify-managers target exercises the latest public packages without changing the bucket.
