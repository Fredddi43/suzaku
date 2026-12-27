//! Persistent on-device OCR text storage and FTS5/LIKE search (`item_ocr`, schema v23).
//!
//! Stores both positive OCR extractions (`has_text = 1`) and negative markers (`has_text = 0`)
//! keyed by `(file_mtime_ns, file_size)` and `catalog_size` so restarts never re-scan unchanged
//! or textless images, and file edits/replacements invalidate only that item's OCR row.

use phoenix_core::{ItemId, PhoenixError, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

/// Still image extensions eligible for on-device OCR indexing.
/// Videos and PDFs are intentionally excluded.
pub const OCR_CAPABLE_EXTS_SQL: &str =
    "('png','jpg','jpeg','jpe','webp','gif','bmp','tif','tiff','ico','heic','heif','avif')";

/// Returns `true` when `ext` (with or without leading dot, any case) is a still image format
/// supported for OCR indexing. Videos and PDFs return `false`.
pub fn is_ocr_capable_ext(ext: &str) -> bool {
    matches!(
        ext.trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "jpe"
            | "webp"
            | "gif"
            | "bmp"
            | "tif"
            | "tiff"
            | "ico"
            | "heic"
            | "heif"
            | "avif"
    )
}

/// `true` for an item (`i`) whose left-joined `item_ocr` row (`io`) is missing or was written for
/// another catalog size.
pub const OCR_STALE_SQL: &str = "(io.item_id IS NULL OR io.catalog_size IS NOT i.size_bytes)";

/// One persisted row in `item_ocr`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemOcrRow {
    pub item_id: ItemId,
    pub file_mtime_ns: i64,
    pub file_size: u64,
    pub has_text: bool,
    pub ocr_text: String,
    pub engine: String,
    pub indexed_at_ms: i64,
}

impl ItemOcrRow {
    /// Builds a positive or negative OCR row from extracted text (trimmed; empty becomes a
    /// negative marker with `has_text = false`).
    pub fn from_extracted(
        item_id: ItemId,
        file_mtime_ns: i64,
        file_size: u64,
        text: &str,
        engine: impl Into<String>,
        indexed_at_ms: i64,
    ) -> Self {
        let trimmed = text.trim();
        Self {
            item_id,
            file_mtime_ns,
            file_size,
            has_text: !trimmed.is_empty(),
            ocr_text: trimmed.to_string(),
            engine: engine.into(),
            indexed_at_ms,
        }
    }

    /// Builds a negative-marker row recording that an image was scanned and contained no text.
    pub fn empty_probe(
        item_id: ItemId,
        file_mtime_ns: i64,
        file_size: u64,
        engine: impl Into<String>,
        indexed_at_ms: i64,
    ) -> Self {
        Self {
            item_id,
            file_mtime_ns,
            file_size,
            has_text: false,
            ocr_text: String::new(),
            engine: engine.into(),
            indexed_at_ms,
        }
    }

    /// Returns `true` if this row matches the current file metadata on disk.
    pub fn matches_file(&self, file_mtime_ns: i64, file_size: u64) -> bool {
        self.file_mtime_ns == file_mtime_ns && self.file_size == file_size
    }
}

/// Summary counts of OCR backfill progress across active still images.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrProgressCounts {
    /// Active still images eligible for OCR indexing.
    pub total_eligible: u64,
    /// Active still images that have a fresh row in `item_ocr` (positive or negative marker).
    pub indexed: u64,
    /// Active still images that have extracted text (`has_text = 1`).
    pub with_text: u64,
}

fn storage(context: &'static str) -> impl Fn(rusqlite::Error) -> PhoenixError {
    move |e| PhoenixError::Storage(format!("{context}: {e}"))
}

const UPSERT_SQL: &str = "
INSERT INTO item_ocr (
    item_id, file_mtime_ns, file_size, catalog_size,
    has_text, ocr_text, engine, indexed_at_ms
)
SELECT
    ?1, ?2, ?3, i.size_bytes,
    ?4, ?5, ?6, ?7
FROM items i
WHERE i.id = ?1
ON CONFLICT(item_id) DO UPDATE SET
    file_mtime_ns = excluded.file_mtime_ns,
    file_size     = excluded.file_size,
    catalog_size  = excluded.catalog_size,
    has_text      = excluded.has_text,
    ocr_text      = excluded.ocr_text,
    engine        = excluded.engine,
    indexed_at_ms = excluded.indexed_at_ms";

fn bind_and_exec_upsert(stmt: &mut rusqlite::Statement<'_>, row: &ItemOcrRow) -> Result<usize> {
    let has_text = i64::from(row.has_text && !row.ocr_text.trim().is_empty());
    let file_size = i64::try_from(row.file_size).unwrap_or(i64::MAX);
    stmt.execute(params![
        i64::from(row.item_id.0),
        row.file_mtime_ns,
        file_size,
        has_text,
        row.ocr_text,
        row.engine,
        row.indexed_at_ms,
    ])
    .map_err(storage("upsert item_ocr"))
}

/// Inserts or updates one item's OCR record. No-op if the item does not exist.
pub fn upsert_item_ocr(conn: &Connection, row: &ItemOcrRow) -> Result<()> {
    let mut stmt = conn
        .prepare_cached(UPSERT_SQL)
        .map_err(storage("prepare upsert item_ocr"))?;
    bind_and_exec_upsert(&mut stmt, row)?;
    Ok(())
}

/// Inserts or updates a batch of OCR records inside an active transaction.
pub fn upsert_item_ocr_batch(tx: &Transaction<'_>, rows: &[ItemOcrRow]) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let mut stmt = tx
        .prepare_cached(UPSERT_SQL)
        .map_err(storage("prepare batch upsert item_ocr"))?;
    let mut written = 0usize;
    for row in rows {
        written += bind_and_exec_upsert(&mut stmt, row)?;
    }
    Ok(written)
}

/// Reads the persisted `item_ocr` row for `item_id`, if present.
pub fn get_item_ocr(conn: &Connection, item_id: ItemId) -> Result<Option<ItemOcrRow>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT item_id, file_mtime_ns, file_size, has_text, ocr_text, engine, indexed_at_ms
             FROM item_ocr WHERE item_id = ?1",
        )
        .map_err(storage("prepare get item_ocr"))?;
    stmt.query_row([i64::from(item_id.0)], |r| {
        Ok(ItemOcrRow {
            item_id: ItemId(r.get::<_, u32>(0)?),
            file_mtime_ns: r.get(1)?,
            file_size: r.get::<_, i64>(2)?.max(0) as u64,
            has_text: r.get::<_, i64>(3)? != 0,
            ocr_text: r.get(4)?,
            engine: r.get(5)?,
            indexed_at_ms: r.get(6)?,
        })
    })
    .optional()
    .map_err(storage("read item_ocr"))
}

/// Deletes any cached `item_ocr` row for `item_id` (e.g. when a file is replaced or re-run).
pub fn delete_item_ocr(conn: &Connection, item_id: ItemId) -> Result<()> {
    conn.execute(
        "DELETE FROM item_ocr WHERE item_id = ?1",
        [i64::from(item_id.0)],
    )
    .map_err(storage("delete item_ocr"))?;
    Ok(())
}

/// Counts eligible still images and how many have fresh OCR records.
pub fn ocr_progress_counts(conn: &Connection) -> Result<OcrProgressCounts> {
    let sql = format!(
        "SELECT
             COUNT(*),
             COALESCE(SUM(CASE WHEN NOT {OCR_STALE_SQL} THEN 1 ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN NOT {OCR_STALE_SQL} AND io.has_text = 1 THEN 1 ELSE 0 END), 0)
         FROM items i
         LEFT JOIN item_ocr io ON io.item_id = i.id
         WHERE i.trashed_at_ms IS NULL
           AND i.kind = 'image'
           AND LOWER(i.ext) IN {OCR_CAPABLE_EXTS_SQL}"
    );
    conn.query_row(&sql, [], |r| {
        Ok(OcrProgressCounts {
            total_eligible: r.get::<_, i64>(0)?.max(0) as u64,
            indexed: r.get::<_, i64>(1)?.max(0) as u64,
            with_text: r.get::<_, i64>(2)?.max(0) as u64,
        })
    })
    .map_err(storage("count item_ocr progress"))
}

/// The FTS5 phrase for `text` (quotes doubled).
pub fn fts_phrase(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

/// A `LIKE … ESCAPE '\'` pattern matching `text` anywhere.
pub fn like_pattern(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

/// SQL fragment (a subquery of item ids) matching items whose OCR text contains the FTS phrase or
/// LIKE pattern bound at `?{param}`, for callers that build SQL search. `like` picks the short-text
/// form ([`like_pattern`]) over the trigram form ([`fts_phrase`]).
pub fn search_subquery(param: usize, like: bool) -> String {
    if like {
        format!(
            "SELECT item_id FROM item_ocr WHERE has_text = 1 AND ocr_text LIKE ?{param} ESCAPE '\\'"
        )
    } else {
        format!("SELECT rowid FROM item_ocr_fts WHERE item_ocr_fts MATCH ?{param}")
    }
}

/// Searches `item_ocr` directly for active (non-trashed) items matching `query` of any length.
pub fn search_item_ids(conn: &Connection, query: &str, limit: usize) -> Result<Vec<ItemId>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit as i64;
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let ids = if tokens.iter().any(|t| t.chars().count() < 3) {
        let patterns: Vec<String> = tokens.iter().map(|t| like_pattern(t)).collect();
        let mut params_vec: Vec<&dyn rusqlite::ToSql> =
            patterns.iter().map(|p| p as &dyn rusqlite::ToSql).collect();
        params_vec.push(&limit);
        let where_clause = (1..=patterns.len())
            .map(|i| format!("o.ocr_text LIKE ?{i} ESCAPE '\\'"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let sql = format!(
            "SELECT o.item_id FROM item_ocr o
             JOIN items i ON i.id = o.item_id
             WHERE i.trashed_at_ms IS NULL AND o.has_text = 1 AND {where_clause}
             ORDER BY o.item_id LIMIT ?{}",
            patterns.len() + 1
        );
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(storage("prepare ocr like search"))?;
        stmt.query_map(rusqlite::params_from_iter(params_vec), |r| {
            r.get::<_, i64>(0)
        })
        .map_err(storage("query ocr like search"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage("read ocr like search"))?
    } else {
        let expr = tokens
            .iter()
            .map(|t| fts_phrase(t))
            .collect::<Vec<_>>()
            .join(" ");
        let mut stmt = conn
            .prepare_cached(
                "SELECT f.rowid FROM item_ocr_fts f
                 JOIN items i ON i.id = f.rowid
                 WHERE item_ocr_fts MATCH ?1 AND i.trashed_at_ms IS NULL
                 ORDER BY f.rank LIMIT ?2",
            )
            .map_err(storage("prepare ocr fts search"))?;
        stmt.query_map(params![expr, limit], |r| r.get::<_, i64>(0))
            .map_err(storage("query ocr fts search"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage("read ocr fts search"))?
    };
    Ok(ids.into_iter().map(|v| ItemId(v as u32)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::run_migrations;

    fn setup_db() -> Connection {
        let mut conn = Connection::open_in_memory().expect("open");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("fk on");
        run_migrations(&mut conn).expect("migrate");
        conn.execute_batch(
            "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms)
             VALUES (1, 'E1', 'screenshot_a', 'png', 'image', 1024, 1, 1),
                    (2, 'E2', 'photo_b', 'jpg', 'image', 2048, 2, 2),
                    (3, 'E3', 'clip_c', 'mp4', 'video', 4096, 3, 3),
                    (4, 'E4', 'doc_d', 'pdf', 'document', 8192, 4, 4);",
        )
        .expect("seed items");
        conn
    }

    #[test]
    fn ocr_capable_ext_allows_still_images_and_rejects_video_and_pdf() {
        for ext in ["png", ".PNG", "jpg", "jpeg", "webp", "heic", "avif", "tiff"] {
            assert!(is_ocr_capable_ext(ext), "expected {ext} to be OCR-capable");
        }
        for ext in ["mp4", "mov", "webm", "pdf", "svg", "mp3", "txt"] {
            assert!(
                !is_ocr_capable_ext(ext),
                "expected {ext} NOT to be OCR-capable"
            );
        }
    }

    #[test]
    fn upsert_negative_marker_update_and_delete_keep_fts_in_sync() {
        let conn = setup_db();

        // Positive extraction
        let row1 = ItemOcrRow::from_extracted(
            ItemId(1),
            100,
            1024,
            "Connection refused: ECONNREFUSED 127.0.0.1 東京",
            "apple-vision",
            500,
        );
        upsert_item_ocr(&conn, &row1).expect("upsert 1");

        // Negative marker
        let row2 = ItemOcrRow::empty_probe(ItemId(2), 200, 2048, "apple-vision", 500);
        upsert_item_ocr(&conn, &row2).expect("upsert 2");

        assert_eq!(get_item_ocr(&conn, ItemId(1)).unwrap(), Some(row1));
        assert_eq!(get_item_ocr(&conn, ItemId(2)).unwrap(), Some(row2));
        assert!(!get_item_ocr(&conn, ItemId(2)).unwrap().unwrap().has_text);

        // Multi-char trigram FTS query
        assert_eq!(
            search_item_ids(&conn, "ECONNREFUSED", 10).unwrap(),
            vec![ItemId(1)]
        );
        // Short (< 3 chars) CJK and ASCII LIKE query
        assert_eq!(search_item_ids(&conn, "東京", 10).unwrap(), vec![ItemId(1)]);
        assert_eq!(search_item_ids(&conn, "12", 10).unwrap(), vec![ItemId(1)]);

        // Progress counts include only active still images (items 1 & 2, excluding mp4 & pdf)
        let counts = ocr_progress_counts(&conn).unwrap();
        assert_eq!(
            counts,
            OcrProgressCounts {
                total_eligible: 2,
                indexed: 2,
                with_text: 1,
            }
        );

        // Update replaces old FTS tokens
        let updated = ItemOcrRow::from_extracted(
            ItemId(1),
            101,
            1024,
            "Fatal error: timeout exceeded",
            "apple-vision",
            600,
        );
        upsert_item_ocr(&conn, &updated).expect("update 1");
        assert!(
            search_item_ids(&conn, "ECONNREFUSED", 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            search_item_ids(&conn, "timeout", 10).unwrap(),
            vec![ItemId(1)]
        );

        // Delete removes from FTS
        delete_item_ocr(&conn, ItemId(1)).expect("delete 1");
        assert!(search_item_ids(&conn, "timeout", 10).unwrap().is_empty());
        assert_eq!(get_item_ocr(&conn, ItemId(1)).unwrap(), None);
    }

    #[test]
    fn deleting_item_cascades_to_item_ocr_and_fts() {
        let conn = setup_db();
        let row = ItemOcrRow::from_extracted(
            ItemId(1),
            100,
            1024,
            "UniqueDiagnosticToken",
            "tesseract",
            500,
        );
        upsert_item_ocr(&conn, &row).expect("upsert");
        assert_eq!(
            search_item_ids(&conn, "UniqueDiagnosticToken", 10).unwrap(),
            vec![ItemId(1)]
        );
        conn.execute("DELETE FROM items WHERE id = 1", [])
            .expect("delete item");
        assert_eq!(get_item_ocr(&conn, ItemId(1)).unwrap(), None);
        assert!(
            search_item_ids(&conn, "UniqueDiagnosticToken", 10)
                .unwrap()
                .is_empty()
        );
    }
}
