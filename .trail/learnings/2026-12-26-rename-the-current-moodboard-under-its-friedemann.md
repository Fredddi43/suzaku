---
title: Rename the current moodboard under its file lock
author: Friedemann
date: 2026-12-26
branch: feat/desktop-updates
touches:
  - crates/phoenix-desktop/src/board.rs
  - crates/phoenix-desktop/src/dialogs.rs
---

The desktop board list is a snapshot. A whole-board upsert during rename can erase newer mobile placements or bring a deleted board back. Save pending canvas work before opening the prompt. Within mutate_boards, rename only the existing board with the same identity and original name. For deletion compare all fields under that lock, since distinct edits can share a timestamp. Reload and require a new decision if the board has changed.
