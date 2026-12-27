---
title: Keep hosted Windows fixtures portable
author: Friedemann
date: 2026-12-27
branch: batch/desktop-and-mobile
touches:
  - crates/phoenix-desktop/src/library/eagle_sync/test_support.rs
  - crates/phoenix-desktop/src/plugins.rs
  - crates/phoenixd/src/api.rs
---

Use FILE_FLAG_BACKUP_SEMANTICS with write access to set directory timestamps on Windows. Point the private reader at an absent path to test retries without moving a live SQLite database. Use the fixture volume root, tempfile names and actual file contents to check path selection across both case-sensitive and case-insensitive volumes. A plugin fixture using cmd echo returned escaped JSON through Rust argv. PowerShell ConvertTo-Json produced the expected response on Windows.
