---
title: "Mobile SQLite catalog: planner without ANALYZE and layout bumps"
author: Friedemann
date: 2026-12-17
branch: t3/optimize-mobile-sqlite-catalog
cost: { minutes: 1, tokens: 1092 }
touches:
  - mobile/src/ui/catalog.ts
  - mobile/src/ui/offline.ts
---

Phones never run ANALYZE on the derived mobile index. Without stats SQLite prefers the (trash=?) prefix of a browse index over a partial index, and a partial index only qualifies when the query repeats its WHERE as literals (trash=0, not the bound trash=?). So digest queries name active_digest with INDEXED BY; check plans in tests without ANALYZE (tests/catalog-aggregates.test.mjs). Any change to an existing catalog table, column, index or stored value encoding must bump CATALOG_FORMAT in catalog.ts (a brand-new table is exempt: CREATE IF NOT EXISTS adds it, and a bump forces a full sync): restoreIndex probes the format table before running schema DDL and drops an older-layout file with rebuild=true. CREATE ... IF NOT EXISTS never upgrades an existing table, and DDL that names a new column throws on an old file, which ends in failed() backoff. Native user_version (5) is a separate, native-only guard. Aggregate reads (counts, tags, duplicate pages) are memoized in OfflineLibrary until the next write(); route every catalog write through write() or the memo goes stale.
