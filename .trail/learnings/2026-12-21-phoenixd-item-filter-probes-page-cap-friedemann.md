---
title: "phoenixd item filter probes: page cap vs count cap"
author: Friedemann
date: 2026-12-21
branch: work/filters-dec21
cost: { minutes: 1, tokens: 1264 }
touches:
  - "crates/phoenixd/src/api.rs#plan_item_filter"
  - "crates/phoenixd/src/api.rs#probe_cap"
---

- `/api/item/list` never counts. `count_matching_items` runs only for Assistant totals (`assistant.rs` `list_intent` and `propose`); update-matching walks rowid windows through `build_item_filter`, which never probes. Judge item page plans by page latency alone: a count win cannot pay for a page loss. Real clients ask for 120 (mobile browse), 200 (server default) or 600 (mobile search) rows, so the page cap usually sits at 120-600 candidates.
- Pages drive by rowid only when every probed candidate fits in `limit + offset` (`probe_cap`). The fixed 4,096 cap made pages 1.5-5x slower at 500-4,000 hits (50k items, page 50) because an ordered walk stops after ~N*page/hits rows, and after `page` rows when matches are the newest. A sqrt(N*page) text cap still lost near its switch and on newest-clustered hits. Don't reintroduce a hit-distribution model.
- Counts keep the 4,096 cap for favourites and folders (50-200x faster below it). Counts do NOT combine item and comment FTS into one UNION ALL list: with a selective `#tag` that read every text hit and was 1.65x slower than the two separate IN lists.
- Bench recipe that matched independent testers: file-backed `PhoenixDb::open`, 50k items, `DELETE FROM sqlite_stat1` before the inserts, then both cleared stats and `PRAGMA analysis_limit=400; ANALYZE`, release build, interleaved runs, plus hit sets clustered at the newest and oldest end of the sort. Load on the box swings 2x between runs; only trust ratios that repeat.
- `planned_filters_return_the_unprobed_rows_for_every_sort_and_page` compares every planned page and count with `build_item_filter` (window mode never probes, so it is main's SQL). Keep its "each outcome occurs" asserts in step when a probe changes.
