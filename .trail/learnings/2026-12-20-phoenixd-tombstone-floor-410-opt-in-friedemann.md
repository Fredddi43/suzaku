---
title: "phoenixd tombstone floor: 410 opt-in and mobile resync"
author: Friedemann
date: 2026-12-20
branch: t3/loop-30-tombstone-gone
touches:
  - crates/phoenixd/src/api.rs
  - crates/phoenixd/src/api_tests.rs
  - docs/design/mobile-v2.md
  - mobile/src/ui/api.ts
  - mobile/src/ui/catalog.ts
  - mobile/src/ui/offline.ts
  - mobile/src/ui/protocol.ts
  - mobile/tests/tombstone-resync.test.mjs
---

## Decided
- phoenixd answers 410 Gone on /api/sync/delta only when the client opts in with checkTombstones=1 and since < schema_meta tombstones_since_ms. Without the opt-in, an older client's full sync would get 410 on its continuation pages (their cursor is an item time, often older than the floor) and loop.
- The final page of any sync bumps nextSince to the floor, so a finished full sync never starts its next incremental sync below it.
- Mobile resync marks every received id in the resync_seen table, page by page in the page's transaction, and deletes unseen items with the final page. The checkpoint carries resync:true so a restart resumes.
- Adding resync_seen did not bump CATALOG_FORMAT: a new table only, CREATE IF NOT EXISTS adds it to old files. A bump forces a full sync of every phone.
## Watch out
- Only incremental syncs (initial sync complete, not resyncing) send the check. A resumed first sync does not.
- Test fixtures that page through deltas must set tombstones_since_ms to 0, or the final-page bump moves nextSince to the migration time.
