---
title: "CI flakes: SQLite lock fairness and worker exit races"
author: Friedemann
date: 2026-12-21
branch: fix/ci-flakes-dec21
cost: { minutes: 1, tokens: 1456 }
touches:
  - crates/phoenix-db/src/schema.rs
  - crates/phoenixd/src/api_tests.rs
  - crates/phoenix-desktop/src/library/eagle_sync/tests.rs
  - crates/phoenix-desktop/src/assets.rs
---

decided: A test that hammers SQLite's write lock in a zero-gap loop must pause between writes (2 ms). SQLite does not queue writers. The waiter's busy handler sleeps between tries, so on a loaded host (seen on macos-ci-host) the other connection exceeds its 5 s busy timeout. The racing Eagle sync test also forces a daemon allocation between chunks with AFTER_CHUNK.
decided: A fresh-file open retries SQLITE_BUSY around page_count and the auto_vacuum write for 60 s (WalRetry quick deadline), letting go of the lock between tries. Setting auto_vacuum on an empty file opens a write transaction, and four concurrent openers under I/O load held locks past 5 s. Only when the file was 0 bytes at the start of the open: an existing database held by a locking_mode=EXCLUSIVE connection must still fail after one busy timeout (about 5 s), not after 60 s.
ruled out: Raising busy_timeout to the 600 s migration value for that step. Failures moved to other openers' reads (page_count, layout catalog_info "Cannot read"): a long-waiting writer keeps PENDING, which blocks new readers.
watch out: In rollback-journal mode, COMMIT of an empty BEGIN IMMEDIATE still fails with BUSY while another connection holds SHARED. ROLLBACK releases at once, so use it to hand a lock from a writer to a reader without a gap.
watch out: phoenixd batch workers write the terminal status (complete/undone) before they clean up and drop the batch claim. A client acting at once on that status can get 409 "Another batch edit is still running". The tests wait for state.batch_active to clear. The item index is not stale here: list reads check data_version.
watch out: catalog_info's read-only connection (shared_lease → checked_moved_target) can still hit "database is locked" under extreme fresh-file contention. It is lease code, left alone.
