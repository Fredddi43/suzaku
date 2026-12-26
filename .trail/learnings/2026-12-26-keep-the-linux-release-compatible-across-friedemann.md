---
title: Keep the Linux release compatible across runner upgrades
author: Friedemann
date: 2026-12-26
branch: verify/v0.1.0
touches:
  - ".github/workflows/release.yml"
  - scripts/linux/build.sh
  - crates/phoenix-desktop/src/updates/install.rs
---

The ubuntu-latest image moved to 26.04 and added mandatory glibc 2.43 symbols to suzaku and suzakud. Build natively for each architecture inside Ubuntu 22.04 on a current hosted runner. Keep the symbol check and the startup smoke tests in the older userspace. Include both architectures in signed updates. A native ARM64 application must never select x86_64 binaries.
