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

/// Deletes all cached `item_ocr` rows (and clears `item_ocr_fts` via triggers) for a full
/// library OCR re-index. Returns the number of rows removed.
pub fn clear_all_item_ocr(conn: &Connection) -> Result<usize> {
    conn.execute("DELETE FROM item_ocr", [])
        .map_err(storage("clear all item_ocr"))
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
           AND i.ext IN {OCR_CAPABLE_EXTS_SQL}"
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

/// SQL fragment (a subquery of item ids) matching items whose OCR text contains the FTS phrase or
/// LIKE pattern bound at `?{param}`, for callers that build SQL search. `like` picks the short-text
/// form ([`crate::search::like_pattern`]) over the trigram form ([`crate::search::fts_phrase`]).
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
    let (fts_tokens, short_tokens): (Vec<&str>, Vec<&str>) =
        tokens.into_iter().partition(|t| t.chars().count() >= 3);

    let ids = if fts_tokens.is_empty() {
        let patterns: Vec<String> = short_tokens
            .iter()
            .map(|t| crate::search::like_pattern(t))
            .collect();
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
    } else if short_tokens.is_empty() {
        let expr = fts_tokens
            .iter()
            .map(|t| crate::search::fts_phrase(t))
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
    } else {
        let expr = fts_tokens
            .iter()
            .map(|t| crate::search::fts_phrase(t))
            .collect::<Vec<_>>()
            .join(" ");
        let patterns: Vec<String> = short_tokens
            .iter()
            .map(|t| crate::search::like_pattern(t))
            .collect();
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(patterns.len() + 2);
        params_vec.push(&expr);
        for p in &patterns {
            params_vec.push(p);
        }
        params_vec.push(&limit);
        let sql = build_ocr_hybrid_sql(patterns.len());
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(storage("prepare ocr hybrid search"))?;
        stmt.query_map(rusqlite::params_from_iter(params_vec), |r| {
            r.get::<_, i64>(0)
        })
        .map_err(storage("query ocr hybrid search"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage("read ocr hybrid search"))?
    };
    Ok(ids.into_iter().map(|v| ItemId(v as u32)).collect())
}

fn build_ocr_hybrid_sql(short_count: usize) -> String {
    let like_filters = (0..short_count)
        .map(|idx| format!("o.ocr_text LIKE ?{} ESCAPE '\\'", idx + 2))
        .collect::<Vec<_>>()
        .join(" AND ");
    let limit_param = short_count + 2;
    format!(
        "WITH fts_hits AS MATERIALIZED (
             SELECT f.rowid AS item_id, f.rank AS rank
             FROM item_ocr_fts f
             WHERE item_ocr_fts MATCH ?1
         )
         SELECT h.item_id
         FROM fts_hits h
         CROSS JOIN item_ocr o ON o.item_id = h.item_id
         CROSS JOIN items i ON i.id = h.item_id
         WHERE +i.trashed_at_ms IS NULL AND +o.has_text = 1 AND {like_filters}
         ORDER BY h.rank, h.item_id
         LIMIT ?{limit_param}"
    )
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

    #[test]
    fn guarded_fts_triggers_skip_negative_markers_and_handle_all_transitions() {
        let conn = setup_db();
        let docsize_count = || -> i64 {
            conn.query_row("SELECT COUNT(*) FROM item_ocr_fts_docsize", [], |r| {
                r.get(0)
            })
            .expect("docsize count")
        };

        // Negative marker inserts must add zero rows to item_ocr_fts_docsize.
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::empty_probe(ItemId(1), 100, 1024, "mock", 10),
        )
        .expect("insert negative 1");
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::empty_probe(ItemId(2), 200, 2048, "mock", 10),
        )
        .expect("insert negative 2");
        assert_eq!(docsize_count(), 0);

        // 0 -> 1 transition indexes the row.
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::from_extracted(ItemId(1), 101, 1024, "AlphaBetaGamma", "mock", 20),
        )
        .expect("0 -> 1");
        assert_eq!(docsize_count(), 1);
        assert_eq!(
            search_item_ids(&conn, "AlphaBeta", 10).unwrap(),
            vec![ItemId(1)]
        );

        // 1 -> 1 metadata-only update with unchanged text keeps FTS intact.
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::from_extracted(ItemId(1), 102, 1024, "AlphaBetaGamma", "mock", 30),
        )
        .expect("1 -> 1 same text");
        assert_eq!(docsize_count(), 1);
        assert_eq!(
            search_item_ids(&conn, "AlphaBeta", 10).unwrap(),
            vec![ItemId(1)]
        );

        // 1 -> 1 changed text replaces old tokens without leaking docsize rows.
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::from_extracted(ItemId(1), 103, 1024, "DeltaEpsilon", "mock", 40),
        )
        .expect("1 -> 1 new text");
        assert_eq!(docsize_count(), 1);
        assert!(search_item_ids(&conn, "AlphaBeta", 10).unwrap().is_empty());
        assert_eq!(
            search_item_ids(&conn, "DeltaEpsilon", 10).unwrap(),
            vec![ItemId(1)]
        );

        // 1 -> 0 transition removes the row from item_ocr_fts_docsize.
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::empty_probe(ItemId(1), 104, 1024, "mock", 50),
        )
        .expect("1 -> 0");
        assert_eq!(docsize_count(), 0);
        assert!(
            search_item_ids(&conn, "DeltaEpsilon", 10)
                .unwrap()
                .is_empty()
        );

        // DELETE of a negative marker leaves FTS empty without error.
        delete_item_ocr(&conn, ItemId(2)).expect("delete negative");
        assert_eq!(docsize_count(), 0);

        // 0 -> 1 followed by DELETE removes from FTS cleanly.
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::from_extracted(ItemId(1), 105, 1024, "ZetaTheta", "mock", 60),
        )
        .expect("re-index 1");
        assert_eq!(docsize_count(), 1);
        delete_item_ocr(&conn, ItemId(1)).expect("delete positive");
        assert_eq!(docsize_count(), 0);
        assert!(search_item_ids(&conn, "ZetaTheta", 10).unwrap().is_empty());
    }

    #[test]
    fn upsert_item_ocr_batch_persists_positive_and_negative_rows_atomically() {
        let mut conn = setup_db();
        let tx = conn.transaction().expect("tx");
        assert_eq!(upsert_item_ocr_batch(&tx, &[]).unwrap(), 0);

        let rows = vec![
            ItemOcrRow::from_extracted(ItemId(1), 100, 1024, "Invoice 4092 東京", "mock", 500),
            ItemOcrRow::empty_probe(ItemId(2), 200, 2048, "mock", 500),
            // Nonexistent item_id is ignored by SELECT ... FROM items WHERE id = ?1.
            ItemOcrRow::from_extracted(ItemId(999), 300, 512, "Ghost", "mock", 500),
        ];
        let written = upsert_item_ocr_batch(&tx, &rows).expect("batch upsert");
        assert_eq!(written, 2);
        tx.commit().expect("commit");

        let docsize: i64 = conn
            .query_row("SELECT COUNT(*) FROM item_ocr_fts_docsize", [], |r| {
                r.get(0)
            })
            .expect("docsize");
        assert_eq!(docsize, 1);
        assert_eq!(
            search_item_ids(&conn, "Invoice", 10).unwrap(),
            vec![ItemId(1)]
        );
        assert_eq!(search_item_ids(&conn, "東京", 10).unwrap(), vec![ItemId(1)]);
        assert!(!get_item_ocr(&conn, ItemId(2)).unwrap().unwrap().has_text);
        assert_eq!(get_item_ocr(&conn, ItemId(999)).unwrap(), None);
    }

    #[test]
    fn short_ocr_queries_use_partial_covering_index_in_query_plan() {
        let mut conn = Connection::open_in_memory().expect("open");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("fk on");
        run_migrations(&mut conn).expect("migrate");

        let tx = conn.transaction().expect("seed tx");
        for i in 1..=200i64 {
            tx.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms)
                 VALUES (?1, ?2, ?3, 'png', 'image', 1024, ?1, ?1)",
                params![i, format!("E{i:05}"), format!("img_{i}")],
            )
            .expect("insert item");
            let row = if i <= 20 {
                ItemOcrRow::from_extracted(
                    ItemId(i as u32),
                    100,
                    1024,
                    &format!("AI receipt 東京 {i}"),
                    "mock",
                    1000,
                )
            } else {
                ItemOcrRow::empty_probe(ItemId(i as u32), 100, 1024, "mock", 1000)
            };
            upsert_item_ocr(&tx, &row).expect("upsert");
        }
        tx.commit().expect("commit seed");
        conn.execute_batch("ANALYZE;").expect("analyze");

        let explain = |sql: &str| -> String {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare explain");
            stmt.query_map([], |r| r.get::<_, String>(3))
                .expect("query explain")
                .map(|r| r.expect("explain row"))
                .collect::<Vec<_>>()
                .join(" | ")
        };

        let sub_sql = search_subquery(1, true).replace("?1", "'%AI%'");
        let sub_plan = explain(&sub_sql);
        assert!(
            sub_plan.contains("COVERING INDEX idx_item_ocr_has_text_cover"),
            "expected covering partial index for search_subquery(1, true), got: {sub_plan}"
        );

        let search_sql = "SELECT o.item_id FROM item_ocr o
             JOIN items i ON i.id = o.item_id
             WHERE i.trashed_at_ms IS NULL AND o.has_text = 1 AND o.ocr_text LIKE '%東京%' ESCAPE '\\'
             ORDER BY o.item_id LIMIT 50";
        let search_plan = explain(search_sql);
        assert!(
            search_plan.contains("COVERING INDEX idx_item_ocr_has_text_cover"),
            "expected covering partial index for short search_item_ids, got: {search_plan}"
        );

        assert_eq!(search_item_ids(&conn, "東京", 50).unwrap().len(), 20);
        assert_eq!(search_item_ids(&conn, "AI", 50).unwrap().len(), 20);
    }

    #[test]
    fn clear_all_item_ocr_removes_rows_and_resets_fts_and_progress() {
        let conn = setup_db();
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::from_extracted(ItemId(1), 100, 1024, "Invoice 9001", "mock", 10),
        )
        .expect("upsert 1");
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::empty_probe(ItemId(2), 200, 2048, "mock", 10),
        )
        .expect("upsert 2");

        let removed = clear_all_item_ocr(&conn).expect("clear all");
        assert_eq!(removed, 2);
        assert_eq!(get_item_ocr(&conn, ItemId(1)).unwrap(), None);
        assert_eq!(get_item_ocr(&conn, ItemId(2)).unwrap(), None);
        assert!(search_item_ids(&conn, "Invoice", 10).unwrap().is_empty());

        let docsize: i64 = conn
            .query_row("SELECT COUNT(*) FROM item_ocr_fts_docsize", [], |r| {
                r.get(0)
            })
            .expect("docsize");
        assert_eq!(docsize, 0);

        assert_eq!(
            ocr_progress_counts(&conn).unwrap(),
            OcrProgressCounts {
                total_eligible: 2,
                indexed: 0,
                with_text: 0,
            }
        );
    }

    #[test]
    fn search_item_ids_hybrid_combines_fts5_with_short_token_post_filter() {
        let conn = setup_db();
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::from_extracted(
                ItemId(1),
                100,
                1024,
                "AI watercolor illustration 東京",
                "tesseract",
                10,
            ),
        )
        .unwrap();
        upsert_item_ocr(
            &conn,
            &ItemOcrRow::from_extracted(
                ItemId(2),
                200,
                2048,
                "traditional watercolor study",
                "tesseract",
                10,
            ),
        )
        .unwrap();

        assert_eq!(
            search_item_ids(&conn, "AI watercolor", 10).unwrap(),
            vec![ItemId(1)]
        );
        assert_eq!(
            search_item_ids(&conn, "東京 watercolor", 10).unwrap(),
            vec![ItemId(1)]
        );
        assert!(
            search_item_ids(&conn, "2D watercolor", 10)
                .unwrap()
                .is_empty()
        );

        // Wipe sqlite_stat1 and reload planner statistics so this tests the no-stat1 plan.
        conn.execute_batch("DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;")
            .unwrap();
        let stat1_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_stat1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stat1_rows, 0);

        let sql = format!("EXPLAIN QUERY PLAN {}", build_ocr_hybrid_sql(1));
        let mut stmt = conn.prepare(&sql).unwrap();
        let steps: Vec<String> = stmt
            .query_map(params!["\"watercolor\"", "%AI%", 50i64], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = steps.join(" | ");
        let scan_h = steps
            .iter()
            .position(|s| s.contains("SCAN h"))
            .unwrap_or_else(|| panic!("expected SCAN h in plan: {joined}"));
        let search_o = steps
            .iter()
            .position(|s| s.contains("SEARCH o USING INTEGER PRIMARY KEY (rowid=?)"))
            .unwrap_or_else(|| panic!("expected SEARCH o by PK in plan: {joined}"));
        let search_i = steps
            .iter()
            .position(|s| s.contains("SEARCH i USING INTEGER PRIMARY KEY (rowid=?)"))
            .unwrap_or_else(|| panic!("expected SEARCH i by PK in plan: {joined}"));
        assert!(
            scan_h < search_o && search_o < search_i,
            "fts_hits must drive item_ocr and items PK probes without sqlite_stat1: {joined}"
        );
    }
}
