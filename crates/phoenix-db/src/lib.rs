//! Canonical SQLite store for Phoenix (D3).
//!
//! Single-writer handle for durable mutations and FTS5 search; planned Wave 1 repositories
//! cover batched item/folder/tag CRUD, 90-day `op_log` undo (D17), and 30-day trash (D23).

pub mod auto_filing;
pub mod comments;
pub mod edits;
pub mod exif;
pub mod folders;
pub mod funscript;
pub mod items;
pub mod layout;
pub mod maintenance;
pub mod manage;
pub mod ocr;
pub mod op_log;
pub mod schema;
pub mod search;
pub mod sync_tracking;
pub mod tags;
pub mod writer;

pub use writer::{PhoenixDb, WriterLock};

/// The SQLite connection type, for helpers that read through a caller's transaction.
pub use rusqlite::Connection as SqlConnection;
