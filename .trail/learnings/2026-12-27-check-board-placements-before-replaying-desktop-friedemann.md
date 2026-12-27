---
title: Check board placements before replaying desktop history
author: Friedemann
date: 2026-12-27
branch: t3/stitch-batch-review-integration
touches:
  - crates/phoenix-core/src/auto_filing.rs
  - crates/phoenix-core/src/lib.rs
  - crates/phoenix-db/Cargo.toml
  - crates/phoenix-db/src/auto_filing.rs
  - crates/phoenix-db/src/op_log.rs
  - crates/phoenix-desktop/src/actions.rs
  - crates/phoenix-desktop/src/app_lock.rs
  - crates/phoenix-desktop/src/app_menu.rs
  - crates/phoenix-desktop/src/auto_import.rs
  - crates/phoenix-desktop/src/auto_import/rules.rs
---

## Decided

Pair each board undo snapshot with the opposite stack entry as the expected layout. Compare placements and board identity under mutate_boards before persisting. While a card edit is still debounced, compare the first pre-edit layout with disk. Reject changes to newly locked cards.

## Tried and ruled out

A whole-board upsert can silently erase placements added on a phone or resurrect a board. The SQLite undo identity check has no board rows to validate.

## Watch out

Keep change_sets.ops_json as the forward operation array. The daemon reads it to check locked folders before undo, and other installed clients may still expect the array. Deduplicate affected IDs when stamping without changing operation count or order.
