---
title: GitHub-hosted builds and isolated Apple signing
author: Friedemann
date: 2026-12-26
branch: ci/hosted-suzaku
touches:
  - ".github/actionlint.yaml"
  - ".github/actions/android-sdk/action.yml"
  - ".github/actions/mobile-tools/action.yml"
  - ".github/workflows/ci-cache-maintenance.yml"
  - ".github/workflows/ci.yml"
  - ".github/workflows/codeql.yml"
  - ".github/workflows/coverage.yml"
  - ".github/workflows/ios-testflight.yml"
  - ".github/workflows/plugin-registry.yml"
  - ".github/workflows/release.yml"
---

## Decided
All GitHub Actions jobs use standard hosted machines. Linux and macOS run nextest, and Windows builds and lints natively. The Apple signing environment is limited to main and version tags. Its distribution profiles append a CI suffix to local names.

## Tried and ruled out
Redirecting job labels alone leaves dependencies on persistent home directories, a GUI login keychain and preinstalled mobile tools. Clean hosted builds need explicit setup and signing.

## Watch out
Both Xcode project settings and export profiles must select the dedicated identity for each target. Keep the signing jobs off pull requests and manual release dry runs. Check both signed exports on main with uploads disabled when rotating certificates.
