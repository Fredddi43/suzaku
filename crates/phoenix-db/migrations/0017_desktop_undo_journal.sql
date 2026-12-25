-- Schema v17: the desktop's Undo / Redo history, kept across restarts and crashes.
--
-- One row per step of `phoenix-desktop`'s undo stack (`stack = 'undo'`) or redo stack
-- (`stack = 'redo'`). `pos` orders a stack (the highest `pos` is the step the next Undo / Redo
-- takes); a step that moves between the stacks is rewritten with a new `pos`. `undo_json` and
-- `redo_json` are the two directions of the step as the desktop serialises them (`format` says
-- which shape; a row of an unknown format is dropped when the history is loaded). `check_json`
-- records who the items, tags and folders the step names next were when it was put on its stack
-- (ids can be reused after a hard delete), so a step never runs against a different row.
--
-- The table lives in the library's own database, so the history is per library. Only the
-- desktop reads or writes it; it caps both stacks (at most 100 steps each, oldest dropped
-- first). Steps are values captured when the edit was made, so the desktop checks every step
-- against the library before running it and drops one that no longer applies, together with
-- every older step on its stack.

CREATE TABLE IF NOT EXISTS desktop_undo_journal (
    id            INTEGER PRIMARY KEY,
    stack         TEXT NOT NULL CHECK (stack IN ('undo', 'redo')),
    pos           INTEGER NOT NULL,
    label         TEXT NOT NULL,
    undo_json     TEXT NOT NULL,
    redo_json     TEXT NOT NULL,
    check_json    TEXT NOT NULL DEFAULT '{}',
    format        INTEGER NOT NULL DEFAULT 1,
    created_at_ms INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_desktop_undo_journal_stack ON desktop_undo_journal (stack, pos);
