-- Schema v10: the undo history of the phone's set-based edits (`update-matching`).
--
-- `mobile_batches` holds one row per batch edit; `mobile_inverse` holds, for every item the
-- batch changed, the value it had before (`previous`, NULL for a column that was NULL). The
-- daemon commits a batch in small chunks, each chunk writing its inverse rows, its item updates
-- and its progress in ONE transaction, so "an inverse row exists" always means "this batch
-- changed that item", whatever happens next. `state` says how far the batch got:
--
-- * `running`   chunks are being applied (or the daemon died part-way: start-up rolls it back);
-- * `complete`  every chunk is applied and the batch can be undone;
-- * `undoing`   an undo restores chunks and deletes the inverse rows it has restored; resumable;
-- * `undone`    the undo finished (history only; no inverse rows are left);
-- * `partial`   a stopped edit or undo left rows that could not be restored yet (the library
--               stayed locked); undo again to finish. Start-up rolls it back;
-- * `failed`    the edit stopped and was rolled back (history only);
-- * `partial_undo` an undo that stopped (reported as `partial`; a restart finishes it as an
--               undo, so it ends `undone`);
-- * `rollingback` the restore of an edit that stopped or was interrupted (reported as
--               `undoing`; resumed as a rollback, so it ends `failed`);
-- * `expiring`  retention is deleting the batch's inverse rows in chunks: it can no longer be
--               undone and is not reported; a restart finishes the deletion.
--
-- Progress columns, for the status route: `planned` rows the current phase will process,
-- `done` rows it has processed, `total` rows the batch changed (the inverse rows it holds),
-- `skipped` rows an undo left alone because someone edited them since, `error` the reason a
-- batch failed or stopped, `action` what the phone asked for (`seen`, `trash`, `rate:4`, ...)
-- and `updated` the time of the last progress write (ms).
--
-- Retention (enforced by the daemon when a batch starts): batches older than 30 days are
-- dropped, then the oldest `complete` batches until at most 16 are left and their `total`s add
-- up to at most 4,000,000 inverse rows (two select-all edits of a 1.5M-item library). The newest
-- batch is always kept. History rows (`undone`, `failed`) hold no inverse rows; the newest 50
-- are kept for 30 days.
--
-- Both tables live in the shared database, so deleting an item cascades into `mobile_inverse`
-- through `item`; `mobile_inverse_item` keeps that cascade an index seek.
--
-- Databases that ran the daemon before this migration already have both tables (without the
-- state and progress columns; every batch in them was a whole, committed one). The columns are
-- added by `schema::apply_0010_mobile_undo` after checking the table, so replaying is harmless;
-- this file holds the idempotent DDL.

CREATE TABLE IF NOT EXISTS mobile_batches (
    id      TEXT PRIMARY KEY,
    field   TEXT NOT NULL,
    applied INTEGER NOT NULL,
    state   TEXT NOT NULL DEFAULT 'complete',
    total   INTEGER NOT NULL DEFAULT 0,
    planned INTEGER NOT NULL DEFAULT 0,
    done    INTEGER NOT NULL DEFAULT 0,
    skipped INTEGER NOT NULL DEFAULT 0,
    error   TEXT,
    action  TEXT NOT NULL DEFAULT '',
    updated INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS mobile_inverse (
    batch    TEXT NOT NULL REFERENCES mobile_batches(id) ON DELETE CASCADE,
    item     INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    previous INTEGER,
    PRIMARY KEY (batch, item)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS mobile_inverse_item ON mobile_inverse (item);
