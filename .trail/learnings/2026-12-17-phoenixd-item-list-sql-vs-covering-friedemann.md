---
title: phoenixd item list SQL vs covering indexes
author: Friedemann
date: 2026-12-17
branch: t3/optimize-daemon-item-list
cost: { minutes: 1, tokens: 1398 }
touches:
  - "crates/phoenixd/src/api.rs#ItemSort"
  - "crates/phoenixd/src/api.rs#build_item_filter"
  - crates/phoenix-db/migrations/0005_filter_indexes.sql
---

- `items.tags_text` holds ALL tag names, suggested ones too, so `idx_items_active_untagged` (`tags_text = ''`) cannot serve the daemon's `untagged` / `is:untagged` filter, which means 'no confirmed tag'. Keep the NOT EXISTS (~7 ms at offset 2k on 50k items).
- Every writer stores `items.ext` via `normalize_ext` (lowercase), so `i.ext IN (...)` equals `lower(i.ext) IN (...)` and lets `idx_items_active_ext_created` serve it (32 ms -> 0.09 ms with created sort). No ext+modified index exists, so the default MODIFIED sort gains nothing there.
- Keep every sort column in ONE direction (rating ties by created_at_ms, same dir as rating) so the covering index walks without a temp B-tree and a keyset cursor can compare a row value.
- `(i.name COLLATE NOCASE, i.id) > (?, ?)` makes SQLite scan, not seek. Spell it `name COLLATE NOCASE >= ?1 AND (name COLLATE NOCASE > ?1 OR id > ?2)`.
- `api.rs` `item_page_plan_tests` asserts the plans with the bundled SQLite. Bench recipe: 50k-row DB from migrations 0001/0002/0004/0005/0007 with `sqlite_stat1` cleared before the inserts (0005's empty-table ANALYZE plus FTS triggers made the load crawl).
