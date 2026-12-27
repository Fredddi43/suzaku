---
title: Preserve pending store reviews for the GitHub 0.1.3 release
author: Friedemann
date: 2026-12-27
branch: release/github-0.1.3
touches:
  - ".github/workflows/release.yml"
  - scripts/test_ci_scope.py
---

Gate all three submission jobs on the release tag before entering store environments. The earlier patch exceptions consulted the initial Apple submission, which no longer matches both Apple products. GitHub downloads, notarization, signed updates, package verification and Pages still run.
