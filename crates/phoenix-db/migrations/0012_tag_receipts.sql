-- A tagger can lose the response after SQLite has committed. Keep the original deltas
-- for the eight most recent named requests so a retry can reconstruct its undo ledger.
CREATE TABLE IF NOT EXISTS tag_write_receipts (
    seq INTEGER PRIMARY KEY,
    request_id TEXT NOT NULL UNIQUE,
    payload_hash BLOB NOT NULL,
    result_json TEXT NOT NULL
);
