---
title: Eagle re-adoption must distinguish local removals from upstream changes
author: Friedemann
date: 2026-12-21
branch: loop/3a356d6f-eagle-state
touches:
  - crates/phoenix-cli/src/main.rs
  - crates/phoenix-db/src/items.rs
  - crates/phoenix-db/src/items/adoption.rs
  - crates/phoenix-db/src/sync_tracking.rs
  - crates/phoenix-desktop/src/library/eagle_sync.rs
  - crates/phoenix-desktop/src/library/eagle_sync/tests.rs
  - crates/phoenix-eagle/src/sync_back.rs
  - crates/phoenix-eagle/tests/support/readoption.rs
  - crates/phoenixd/src/state.rs
---

## Decided
Use the database adoption writer for the CLI scanner and cache, desktop sync and daemon. It reads local state under the item write transaction and restores the edit mask after each item. A second entry for the same Eagle id in one chunk must still see the original user bits. Unsent local relation edits live in eagle_tag_edits and eagle_folder_edits (added 1 or 0, opposite edits cancel). A row expires when an adoption reads an Eagle list that agrees with it, or when sync-back clears the item's eagle_dirty row (clear_synced_relations). Pending rows re-queue eagle_dirty explicitly, because rewrites under the marker queue nothing. A tag Eagle confirms replaces a local pending suggestion.

## Tried and ruled out
A union of tag lists revives local removals and stale Eagle tags. The outgoing dirty queue can be drained and has no per-relation history. Edit rows that never expire block later Eagle edits, and sync-back's merge_list then writes the stale local state back over Eagle. Keeping a confirmed local tag only because its source is not eagle-import has the same problem once the tag has reached Eagle.

## Watch out
The incoming transaction brackets replacement of join rows with the eagle_importing marker. Otherwise the tracking triggers record the import as local edits and queue the item. Binaries without relation tracking accept any trigger set with eagle_dirty_version 2 and the same names, so that key stays 2. The relation triggers carry their own eagle_relation_tracking version, and installed() checks the trigger bodies. Reinstalling reconciles the rows with the current joins and seeds add rows only for items still in eagle_dirty (confirmed non-Eagle tags and Eagle folder memberships; every such tag before eagle_dirty_seeded). Seeding unqueued items revives tags Eagle removed after they were synced. A higher eagle_dirty_version is a newer binary's and is left alone, except the unreleased 3 that still has eagle_removed_tags. Removals made before tracking cannot be recovered. Check all entry points with the shared disposable fixture in phoenix-eagle/tests/support/readoption.rs.
