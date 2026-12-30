//! Persistent camera EXIF metadata storage and indexed SQL filtering (`item_exif`, schema v22).
//!
//! Stores both positive EXIF extractions (`has_exif = 1`) and negative probe markers
//! (`has_exif = 0`) keyed by `(file_mtime_ns, file_size)` so restarts never re-scan image headers
//! on disk and single-item edits only update that item's row.

use std::fmt::Write as _;

use phoenix_core::{ItemId, PhoenixError, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params, types::Value};
use serde::{Deserialize, Serialize};

/// Extensions whose original image containers may hold standard camera EXIF metadata.
pub const EXIF_CAPABLE_EXTS_SQL: &str = "('jpg','jpeg','jpe','webp','tif','tiff','png','heic','heif','avif','dng','cr2','cr3','nef','arw','orf','rw2','pef','raf','srw')";

/// Returns `true` when `ext` (with or without leading dot, any case) is an image format that can
/// carry camera EXIF metadata.
pub fn is_exif_capable_ext(ext: &str) -> bool {
    phoenix_core::ingest::is_raw_ext(ext)
        || matches!(
            ext.trim()
                .trim_start_matches('.')
                .to_ascii_lowercase()
                .as_str(),
            "jpg" | "jpeg" | "jpe" | "webp" | "tif" | "tiff" | "png" | "heic" | "heif" | "avif"
        )
}

/// `true` for an item (`i`) whose left-joined `item_exif` row (`ie`) is missing, was written for
/// another catalog size, or has not yet been probed for GPS coordinates (`gps_probed = 0`, e.g.
/// upgraded from schema v24). Rows record the size and `gps_probed = 1` at probe time, so one
/// probe always settles an item.
pub const EXIF_STALE_SQL: &str =
    "(ie.item_id IS NULL OR ie.catalog_size IS NOT i.size_bytes OR ie.gps_probed = 0)";

/// Epsilon tolerances matching `phoenix-desktop`'s `ExifFilter::matches`.
pub const APERTURE_EPS: f64 = 0.05;
pub const FOCAL_LENGTH_EPS: f64 = 0.25;
pub const EXPOSURE_EPS: f64 = 1e-6;

/// One persisted row in `item_exif`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemExifRow {
    pub item_id: ItemId,
    pub file_mtime_ns: i64,
    pub file_size: u64,
    pub has_exif: bool,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub camera_label: Option<String>,
    pub lens_model: Option<String>,
    pub iso: Option<u32>,
    pub aperture: Option<f64>,
    pub focal_length_mm: Option<f64>,
    pub focal_length_35mm: Option<u32>,
    pub exposure_secs: Option<f64>,
    pub exposure_label: Option<String>,
    pub taken_at: Option<String>,
    pub gps_lat: Option<f64>,
    pub gps_lon: Option<f64>,
    pub gps_alt_m: Option<f64>,
    pub gps_probed: bool,
    pub indexed_at_ms: i64,
}

impl ItemExifRow {
    /// Builds a negative-probe row recording that an image was inspected and has no camera/GPS EXIF.
    pub fn empty_probe(
        item_id: ItemId,
        file_mtime_ns: i64,
        file_size: u64,
        indexed_at_ms: i64,
    ) -> Self {
        Self {
            item_id,
            file_mtime_ns,
            file_size,
            has_exif: false,
            camera_make: None,
            camera_model: None,
            camera_label: None,
            lens_model: None,
            iso: None,
            aperture: None,
            focal_length_mm: None,
            focal_length_35mm: None,
            exposure_secs: None,
            exposure_label: None,
            taken_at: None,
            gps_lat: None,
            gps_lon: None,
            gps_alt_m: None,
            gps_probed: true,
            indexed_at_ms,
        }
    }

    /// Computes a clean combined camera label (`"Canon EOS R5"` instead of `"Canon Canon EOS R5"`).
    pub fn resolved_camera_label(&self) -> Option<String> {
        if let Some(label) = self.camera_label.as_deref().map(str::trim)
            && !label.is_empty()
        {
            return Some(label.to_string());
        }
        compute_camera_label(self.camera_make.as_deref(), self.camera_model.as_deref())
    }

    /// Validated `(lat, lon)` pair when both coordinates are finite, in WGS-84 bounds, and not
    /// the `(0.0, 0.0)` no-fix sentinel.
    pub fn valid_gps_coords(&self) -> Option<(f64, f64)> {
        let lat = self.gps_lat?;
        let lon = self.gps_lon?;
        (lat.is_finite()
            && lon.is_finite()
            && (-90.0..=90.0).contains(&lat)
            && (-180.0..=180.0).contains(&lon)
            && !(lat == 0.0 && lon == 0.0))
            .then_some((lat, lon))
    }

    /// Returns `true` when any camera or GPS EXIF field is populated.
    pub fn has_any_metadata(&self) -> bool {
        self.camera_make.is_some()
            || self.camera_model.is_some()
            || self.camera_label.is_some()
            || self.lens_model.is_some()
            || self.iso.is_some()
            || self.aperture.is_some()
            || self.focal_length_mm.is_some()
            || self.focal_length_35mm.is_some()
            || self.exposure_secs.is_some()
            || self.taken_at.is_some()
            || self.valid_gps_coords().is_some()
    }
}

/// Clean combined camera label (`"Canon EOS R5"` instead of `"Canon Canon EOS R5"`).
pub fn compute_camera_label(make: Option<&str>, model: Option<&str>) -> Option<String> {
    let make = make.map(str::trim).filter(|s| !s.is_empty());
    let model = model.map(str::trim).filter(|s| !s.is_empty());
    match (make, model) {
        (Some(make), Some(model)) => {
            if model
                .to_ascii_lowercase()
                .starts_with(&make.to_ascii_lowercase())
            {
                Some(model.to_string())
            } else {
                Some(format!("{make} {model}"))
            }
        }
        (None, Some(model)) => Some(model.to_string()),
        (Some(make), None) => Some(make.to_string()),
        (None, None) => None,
    }
}

/// SQL filter specification matching `phoenix-desktop`'s `ExifFilter`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExifSqlFilter<'a> {
    pub camera_text: &'a str,
    pub lens_text: &'a str,
    pub iso_min: Option<u32>,
    pub iso_max: Option<u32>,
    pub aperture_min: Option<f64>,
    pub aperture_max: Option<f64>,
    pub focal_length_min: Option<f64>,
    pub focal_length_max: Option<f64>,
    pub exposure_min: Option<f64>,
    pub exposure_max: Option<f64>,
    pub has_gps: Option<bool>,
    pub gps_bbox: Option<phoenix_core::GeoBbox>,
}

impl<'a> ExifSqlFilter<'a> {
    pub fn is_empty(&self) -> bool {
        self.camera_text.trim().is_empty()
            && self.lens_text.trim().is_empty()
            && self.iso_min.is_none()
            && self.iso_max.is_none()
            && self.aperture_min.is_none()
            && self.aperture_max.is_none()
            && self.focal_length_min.is_none()
            && self.focal_length_max.is_none()
            && self.exposure_min.is_none()
            && self.exposure_max.is_none()
            && self.has_gps.is_none()
            && self.gps_bbox.is_none()
    }

    /// True when the ONLY active predicate is `-has:gps` (`has_gps == Some(false)`), which matches
    /// items lacking GPS coordinates (including non-EXIF items that have no `item_exif` row).
    pub fn is_negated_gps_only(&self) -> bool {
        self.has_gps == Some(false)
            && self.gps_bbox.is_none()
            && self.camera_text.trim().is_empty()
            && self.lens_text.trim().is_empty()
            && self.iso_min.is_none()
            && self.iso_max.is_none()
            && self.aperture_min.is_none()
            && self.aperture_max.is_none()
            && self.focal_length_min.is_none()
            && self.focal_length_max.is_none()
            && self.exposure_min.is_none()
            && self.exposure_max.is_none()
    }

    /// Appends SQLite `WHERE` predicates against `item_exif` (aliased as `alias`) and pushes
    /// positional parameters into `bind_vals` (1-indexed `?N`).
    pub fn build_where_clauses(&self, alias: &str, bind_vals: &mut Vec<Value>) -> Vec<String> {
        let mut clauses = Vec::new();
        let bind = |v: Value, bind_vals: &mut Vec<Value>| {
            bind_vals.push(v);
            bind_vals.len()
        };

        let cam_q = self.camera_text.trim();
        if !cam_q.is_empty() {
            let idx = bind(Value::Text(crate::search::like_pattern(cam_q)), bind_vals);
            clauses.push(format!(
                "({alias}.camera_label IS NOT NULL AND {alias}.camera_label LIKE ?{idx} ESCAPE '\\')"
            ));
        }

        let lens_q = self.lens_text.trim();
        if !lens_q.is_empty() {
            let idx = bind(Value::Text(crate::search::like_pattern(lens_q)), bind_vals);
            clauses.push(format!(
                "({alias}.lens_model IS NOT NULL AND {alias}.lens_model LIKE ?{idx} ESCAPE '\\')"
            ));
        }

        if self.iso_min.is_some() || self.iso_max.is_some() {
            clauses.push(format!("{alias}.iso IS NOT NULL"));
            if let Some(lo) = self.iso_min {
                let idx = bind(Value::Integer(i64::from(lo)), bind_vals);
                clauses.push(format!("{alias}.iso >= ?{idx}"));
            }
            if let Some(hi) = self.iso_max {
                let idx = bind(Value::Integer(i64::from(hi)), bind_vals);
                clauses.push(format!("{alias}.iso <= ?{idx}"));
            }
        }

        for (col, min, max, eps) in [
            (
                "aperture",
                self.aperture_min,
                self.aperture_max,
                APERTURE_EPS,
            ),
            (
                "focal_length_mm",
                self.focal_length_min,
                self.focal_length_max,
                FOCAL_LENGTH_EPS,
            ),
            (
                "exposure_secs",
                self.exposure_min,
                self.exposure_max,
                EXPOSURE_EPS,
            ),
        ] {
            if min.is_some() || max.is_some() {
                clauses.push(format!("{alias}.{col} IS NOT NULL"));
                if let Some(lo) = min {
                    if !lo.is_finite() {
                        clauses.push("0".to_string());
                    } else {
                        let idx = bind(Value::Real(lo - eps), bind_vals);
                        clauses.push(format!("{alias}.{col} >= ?{idx}"));
                    }
                }
                if let Some(hi) = max {
                    if !hi.is_finite() {
                        clauses.push("0".to_string());
                    } else {
                        let idx = bind(Value::Real(hi + eps), bind_vals);
                        clauses.push(format!("{alias}.{col} <= ?{idx}"));
                    }
                }
            }
        }

        if self.has_gps == Some(false) && self.gps_bbox.is_some() {
            clauses.push("0".to_string());
        } else {
            if self.has_gps == Some(true) || self.gps_bbox.is_some() {
                clauses.push(format!("{alias}.gps_lat IS NOT NULL"));
                clauses.push(format!("{alias}.gps_lon IS NOT NULL"));
            }
            if let Some(bbox) = self.gps_bbox {
                if !bbox.min_lat.is_finite()
                    || !bbox.max_lat.is_finite()
                    || !bbox.min_lon.is_finite()
                    || !bbox.max_lon.is_finite()
                    || bbox.min_lat > bbox.max_lat
                    || bbox.min_lon > bbox.max_lon
                {
                    clauses.push("0".to_string());
                } else {
                    let i_min_lat = bind(Value::Real(bbox.min_lat), bind_vals);
                    let i_max_lat = bind(Value::Real(bbox.max_lat), bind_vals);
                    let i_min_lon = bind(Value::Real(bbox.min_lon), bind_vals);
                    let i_max_lon = bind(Value::Real(bbox.max_lon), bind_vals);
                    clauses.push(format!("{alias}.gps_lat >= ?{i_min_lat}"));
                    clauses.push(format!("{alias}.gps_lat <= ?{i_max_lat}"));
                    clauses.push(format!("{alias}.gps_lon >= ?{i_min_lon}"));
                    clauses.push(format!("{alias}.gps_lon <= ?{i_max_lon}"));
                }
            }
            if self.has_gps == Some(false) {
                clauses.push(format!(
                    "({alias}.gps_lat IS NULL OR {alias}.gps_lon IS NULL)"
                ));
            }
        }

        clauses
    }

    /// Pushes an indexed SQL predicate constraining `{item_alias}.id` to items matching this
    /// filter in `item_exif`.
    pub fn push_item_subquery_sql(
        &self,
        item_alias: &str,
        wheres: &mut Vec<String>,
        bind_vals: &mut Vec<Value>,
    ) {
        if self.is_empty() {
            return;
        }
        if self.has_gps == Some(false) && self.gps_bbox.is_some() {
            wheres.push("0".to_string());
            return;
        }
        if self.is_negated_gps_only() {
            wheres.push(format!(
                "NOT EXISTS (SELECT 1 FROM item_exif ie \
                 WHERE ie.item_id = {item_alias}.id AND ie.gps_lat IS NOT NULL AND ie.gps_lon IS NOT NULL)"
            ));
            return;
        }
        let clauses = self.build_where_clauses("ie", bind_vals);
        if clauses.is_empty() {
            return;
        }
        wheres.push(format!(
            "{item_alias}.id IN (SELECT ie.item_id FROM item_exif ie WHERE {})",
            clauses.join(" AND ")
        ));
    }
}

fn sql_err(context: &'static str) -> impl FnOnce(rusqlite::Error) -> PhoenixError {
    move |e| PhoenixError::Storage(format!("{context}: {e}"))
}

const UPSERT_EXIF_SQL: &str = "
INSERT INTO item_exif (
    item_id, file_mtime_ns, file_size, has_exif,
    camera_make, camera_model, camera_label, lens_model,
    iso, aperture, focal_length_mm, focal_length_35mm,
    exposure_secs, exposure_label, taken_at,
    gps_lat, gps_lon, gps_alt_m, gps_probed,
    indexed_at_ms, catalog_size
)
SELECT
    ?1, ?2, ?3, ?4,
    ?5, ?6, ?7, ?8,
    ?9, ?10, ?11, ?12,
    ?13, ?14, ?15,
    ?16, ?17, ?18, ?19,
    ?20, i.size_bytes
FROM items i
WHERE i.id = ?1
ON CONFLICT(item_id) DO UPDATE SET
    file_mtime_ns     = excluded.file_mtime_ns,
    file_size         = excluded.file_size,
    has_exif          = excluded.has_exif,
    camera_make       = excluded.camera_make,
    camera_model      = excluded.camera_model,
    camera_label      = excluded.camera_label,
    lens_model        = excluded.lens_model,
    iso               = excluded.iso,
    aperture          = excluded.aperture,
    focal_length_mm   = excluded.focal_length_mm,
    focal_length_35mm = excluded.focal_length_35mm,
    exposure_secs     = excluded.exposure_secs,
    exposure_label    = excluded.exposure_label,
    taken_at          = excluded.taken_at,
    gps_lat           = excluded.gps_lat,
    gps_lon           = excluded.gps_lon,
    gps_alt_m         = excluded.gps_alt_m,
    gps_probed        = excluded.gps_probed,
    indexed_at_ms     = excluded.indexed_at_ms,
    catalog_size      = excluded.catalog_size
";

fn clean_f64(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite())
}

fn exec_upsert(stmt: &mut rusqlite::Statement<'_>, row: &ItemExifRow) -> rusqlite::Result<usize> {
    let camera_label = row.resolved_camera_label();
    let has_exif = row.has_exif || row.has_any_metadata() || camera_label.is_some();
    let file_size = i64::try_from(row.file_size).unwrap_or(i64::MAX);
    let (gps_lat, gps_lon) = match row.valid_gps_coords() {
        Some((lat, lon)) => (Some(lat), Some(lon)),
        None => (None, None),
    };
    let gps_alt_m = if gps_lat.is_some() {
        clean_f64(row.gps_alt_m)
    } else {
        None
    };
    stmt.execute(params![
        i64::from(row.item_id.0),
        row.file_mtime_ns,
        file_size,
        i64::from(has_exif),
        row.camera_make.as_deref(),
        row.camera_model.as_deref(),
        camera_label.as_deref(),
        row.lens_model.as_deref(),
        row.iso.map(i64::from),
        clean_f64(row.aperture),
        clean_f64(row.focal_length_mm),
        row.focal_length_35mm.map(i64::from),
        clean_f64(row.exposure_secs),
        row.exposure_label.as_deref(),
        row.taken_at.as_deref(),
        gps_lat,
        gps_lon,
        gps_alt_m,
        i64::from(row.gps_probed),
        row.indexed_at_ms,
    ])
}

/// Inserts or updates a single item's EXIF row.
pub fn upsert_item_exif(conn: &Connection, row: &ItemExifRow) -> Result<()> {
    let mut stmt = conn
        .prepare_cached(UPSERT_EXIF_SQL)
        .map_err(sql_err("prepare upsert item_exif"))?;
    exec_upsert(&mut stmt, row).map_err(sql_err("upsert item_exif"))?;
    Ok(())
}

/// Inserts or updates a batch of EXIF rows inside an open transaction.
pub fn upsert_item_exif_batch(tx: &Transaction<'_>, rows: &[ItemExifRow]) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let mut stmt = tx
        .prepare_cached(UPSERT_EXIF_SQL)
        .map_err(sql_err("prepare batch upsert item_exif"))?;
    let mut written = 0usize;
    for row in rows {
        written += exec_upsert(&mut stmt, row).map_err(sql_err("batch upsert item_exif"))?;
    }
    Ok(written)
}

/// Fetches the persisted EXIF row for `item_id`, if indexed.
pub fn get_item_exif(conn: &Connection, item_id: ItemId) -> Result<Option<ItemExifRow>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT item_id, file_mtime_ns, file_size, has_exif,
                    camera_make, camera_model, camera_label, lens_model,
                    iso, aperture, focal_length_mm, focal_length_35mm,
                    exposure_secs, exposure_label, taken_at,
                    gps_lat, gps_lon, gps_alt_m, gps_probed,
                    indexed_at_ms
             FROM item_exif
             WHERE item_id = ?1",
        )
        .map_err(sql_err("prepare get item_exif"))?;
    stmt.query_row([i64::from(item_id.0)], |r| {
        let id = u32::try_from(r.get::<_, i64>(0)?).unwrap_or(0);
        let file_size = u64::try_from(r.get::<_, i64>(2)?.max(0)).unwrap_or(0);
        let iso = r
            .get::<_, Option<i64>>(8)?
            .and_then(|v| u32::try_from(v).ok());
        let focal_length_35mm = r
            .get::<_, Option<i64>>(11)?
            .and_then(|v| u32::try_from(v).ok());
        Ok(ItemExifRow {
            item_id: ItemId(id),
            file_mtime_ns: r.get(1)?,
            file_size,
            has_exif: r.get::<_, i64>(3)? != 0,
            camera_make: r.get(4)?,
            camera_model: r.get(5)?,
            camera_label: r.get(6)?,
            lens_model: r.get(7)?,
            iso,
            aperture: r.get(9)?,
            focal_length_mm: r.get(10)?,
            focal_length_35mm,
            exposure_secs: r.get(12)?,
            exposure_label: r.get(13)?,
            taken_at: r.get(14)?,
            gps_lat: r.get(15)?,
            gps_lon: r.get(16)?,
            gps_alt_m: r.get(17)?,
            gps_probed: r.get::<_, i64>(18)? != 0,
            indexed_at_ms: r.get(19)?,
        })
    })
    .optional()
    .map_err(sql_err("get item_exif"))
}

/// Deletes any cached EXIF row for `item_id` (e.g. when an image file is replaced or cleared).
pub fn delete_item_exif(conn: &Connection, item_id: ItemId) -> Result<()> {
    conn.execute(
        "DELETE FROM item_exif WHERE item_id = ?1",
        [i64::from(item_id.0)],
    )
    .map_err(sql_err("delete item_exif"))?;
    Ok(())
}

/// Returns sorted `item_id`s from `item_exif` matching `filter` using partial indexes.
pub fn query_matching_item_ids(conn: &Connection, filter: &ExifSqlFilter<'_>) -> Result<Vec<u32>> {
    if filter.is_empty() {
        return Ok(Vec::new());
    }
    let mut binds = Vec::new();
    let clauses = filter.build_where_clauses("ie", &mut binds);
    if clauses.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT ie.item_id FROM item_exif ie WHERE {}",
        clauses.join(" AND ")
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(sql_err("prepare exif filter query"))?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(binds.iter()), |r| {
            r.get::<_, u32>(0)
        })
        .map_err(sql_err("execute exif filter query"))?;
    let mut ids = Vec::new();
    for row in rows {
        ids.push(row.map_err(sql_err("read exif filter hit"))?);
    }
    ids.sort_unstable();
    Ok(ids)
}

fn json_u32_array(ids: &[u32]) -> String {
    let mut out = String::with_capacity(ids.len() * 7 + 2);
    out.push('[');
    for (idx, id) in ids.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let _ = write!(out, "{id}");
    }
    out.push(']');
    out
}

/// Evaluates `filter` strictly within a pre-narrowed `candidate_ids` slice.
///
/// Returns `(matched_ids, unindexed_ids)`, both sorted ascending:
/// - `matched_ids`: candidates already present in `item_exif` that satisfy `filter`.
/// - `unindexed_ids`: candidates with no row in `item_exif` yet (neither positive nor negative).
pub fn query_matching_within_candidates(
    conn: &Connection,
    filter: &ExifSqlFilter<'_>,
    candidate_ids: &[u32],
) -> Result<(Vec<u32>, Vec<u32>)> {
    if candidate_ids.is_empty() || filter.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let json_ids = json_u32_array(candidate_ids);

    // 1. Matched candidates already in `item_exif` (PK lookup per narrowed candidate).
    //    Any stale-size rows are also returned in `unindexed` so the caller can re-probe them
    //    on disk and replace stale results when the file is reachable, while still gracefully
    //    serving persisted EXIF if an external/network volume is offline.
    let mut binds = vec![Value::Text(json_ids.clone())];
    let clauses = filter.build_where_clauses("ie", &mut binds);
    let matched_sql = format!(
        "SELECT ie.item_id
         FROM json_each(?1) c
         JOIN item_exif ie ON ie.item_id = CAST(c.value AS INTEGER)
         WHERE {}",
        clauses.join(" AND ")
    );
    let mut matched = Vec::new();
    {
        let mut stmt = conn
            .prepare(&matched_sql)
            .map_err(sql_err("prepare narrowed exif match query"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                r.get::<_, u32>(0)
            })
            .map_err(sql_err("execute narrowed exif match query"))?;
        for row in rows {
            matched.push(row.map_err(sql_err("read narrowed exif match"))?);
        }
    }
    matched.sort_unstable();
    matched.dedup();

    // 2. Unindexed or stale-size candidates missing a fresh row in `item_exif`.
    let mut unindexed = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT i.id
                 FROM json_each(?1) c
                 JOIN items i ON i.id = CAST(c.value AS INTEGER)
                 LEFT JOIN item_exif ie ON ie.item_id = i.id
                 WHERE {EXIF_STALE_SQL}"
            ))
            .map_err(sql_err("prepare narrowed unindexed exif query"))?;
        let rows = stmt
            .query_map([json_ids], |r| r.get::<_, u32>(0))
            .map_err(sql_err("execute narrowed unindexed exif query"))?;
        for row in rows {
            unindexed.push(row.map_err(sql_err("read narrowed unindexed exif"))?);
        }
    }
    unindexed.sort_unstable();
    unindexed.dedup();

    Ok((matched, unindexed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{configure_connection, run_migrations};

    fn test_conn() -> Connection {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");
        for i in 1..=5u32 {
            conn.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                 VALUES (?1, ?2, ?3, 'jpg', 'image', ?1, ?1)",
                params![i, format!("EXIF{i:04}"), format!("photo_{i}")],
            )
            .expect("insert item");
        }
        conn
    }

    #[test]
    fn upsert_get_query_and_narrowed_candidates_work() {
        let conn = test_conn();
        let sony = ItemExifRow {
            item_id: ItemId(1),
            file_mtime_ns: 100,
            file_size: 4096,
            has_exif: true,
            camera_make: Some("SONY".into()),
            camera_model: Some("ILCE-7M4".into()),
            camera_label: None,
            lens_model: Some("FE 50mm F1.4 GM".into()),
            iso: Some(800),
            aperture: Some(2.8),
            focal_length_mm: Some(50.0),
            focal_length_35mm: Some(50),
            exposure_secs: Some(0.004),
            exposure_label: Some("1/250 s".into()),
            taken_at: Some("2026-06-15 14:23:10".into()),
            gps_lat: Some(35.6762),
            gps_lon: Some(139.6503),
            gps_alt_m: Some(42.0),
            gps_probed: true,
            indexed_at_ms: 1000,
        };
        let canon = ItemExifRow {
            item_id: ItemId(2),
            file_mtime_ns: 200,
            file_size: 8192,
            has_exif: true,
            camera_make: Some("Canon".into()),
            camera_model: Some("Canon EOS R5".into()),
            camera_label: None,
            lens_model: Some("RF 85mm F1.2L".into()),
            iso: Some(100),
            aperture: Some(1.4),
            focal_length_mm: Some(85.0),
            focal_length_35mm: Some(85),
            exposure_secs: Some(0.001),
            exposure_label: Some("1/1000 s".into()),
            taken_at: Some("2026-06-16 10:00:00".into()),
            gps_lat: None,
            gps_lon: None,
            gps_alt_m: None,
            gps_probed: true,
            indexed_at_ms: 1000,
        };
        upsert_item_exif(&conn, &sony).expect("upsert sony");
        upsert_item_exif(&conn, &canon).expect("upsert canon");
        upsert_item_exif(&conn, &ItemExifRow::empty_probe(ItemId(3), 300, 1024, 1000))
            .expect("upsert negative probe");
        // Items 4 and 5 intentionally left unindexed.

        let loaded = get_item_exif(&conn, ItemId(1))
            .expect("get")
            .expect("present");
        assert_eq!(loaded.camera_label.as_deref(), Some("SONY ILCE-7M4"));
        assert_eq!(loaded.iso, Some(800));

        let canon_loaded = get_item_exif(&conn, ItemId(2))
            .expect("get")
            .expect("present");
        assert_eq!(canon_loaded.camera_label.as_deref(), Some("Canon EOS R5"));

        // Global indexed query.
        let filter = ExifSqlFilter {
            camera_text: "sony",
            iso_min: Some(400),
            ..ExifSqlFilter::default()
        };
        assert_eq!(query_matching_item_ids(&conn, &filter).unwrap(), vec![1]);

        // Narrowed candidate query distinguishes matched, negative-cached (3), and unindexed (4).
        let (matched, unindexed) =
            query_matching_within_candidates(&conn, &filter, &[1, 2, 3, 4]).unwrap();
        assert_eq!(matched, vec![1]);
        assert_eq!(unindexed, vec![4]);

        // GPS filters: has_gps = Some(true), bbox, and has_gps = Some(false).
        assert_eq!(loaded.gps_lat, Some(35.6762));
        assert_eq!(loaded.gps_lon, Some(139.6503));
        assert_eq!(loaded.gps_alt_m, Some(42.0));
        assert!(loaded.gps_probed);

        let has_gps_filter = ExifSqlFilter {
            has_gps: Some(true),
            ..ExifSqlFilter::default()
        };
        assert_eq!(
            query_matching_item_ids(&conn, &has_gps_filter).unwrap(),
            vec![1]
        );

        let tokyo_bbox = ExifSqlFilter {
            gps_bbox: phoenix_core::GeoBbox::new(35.0, 139.0, 36.0, 140.0),
            ..ExifSqlFilter::default()
        };
        assert_eq!(
            query_matching_item_ids(&conn, &tokyo_bbox).unwrap(),
            vec![1]
        );

        let paris_bbox = ExifSqlFilter {
            gps_bbox: phoenix_core::GeoBbox::new(48.0, 2.0, 49.0, 3.0),
            ..ExifSqlFilter::default()
        };
        assert!(
            query_matching_item_ids(&conn, &paris_bbox)
                .unwrap()
                .is_empty()
        );

        // Negated GPS subquery matches items lacking GPS (including unindexed items 4 & 5).
        let no_gps_filter = ExifSqlFilter {
            has_gps: Some(false),
            ..ExifSqlFilter::default()
        };
        assert!(no_gps_filter.is_negated_gps_only());
        let mut wheres = Vec::new();
        let mut binds = Vec::new();
        no_gps_filter.push_item_subquery_sql("i", &mut wheres, &mut binds);
        let sql = format!(
            "SELECT i.id FROM items i WHERE {} ORDER BY i.id",
            wheres.join(" AND ")
        );
        let ids: Vec<u32> = conn
            .prepare(&sql)
            .unwrap()
            .query_map(rusqlite::params_from_iter(binds.iter()), |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(ids, vec![2, 3, 4, 5]);
    }

    #[test]
    fn exif_capable_allowlist_includes_all_camera_raw_extensions() {
        for ext in phoenix_core::ingest::RAW_EXTENSIONS {
            assert!(is_exif_capable_ext(ext), "{ext} should be EXIF-capable");
            assert!(
                is_exif_capable_ext(&format!(".{}", ext.to_ascii_uppercase())),
                ".{} should be EXIF-capable",
                ext.to_ascii_uppercase()
            );
            assert!(
                EXIF_CAPABLE_EXTS_SQL.contains(&format!("'{ext}'")),
                "EXIF_CAPABLE_EXTS_SQL missing {ext}"
            );
        }
        assert!(!is_exif_capable_ext("mp4"));
        assert!(!is_exif_capable_ext("zip"));
    }

    #[test]
    fn upsert_item_exif_batch_skips_deleted_items_without_fk_rollback() {
        let mut conn = Connection::open_in_memory().expect("open");
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        crate::schema::run_migrations(&mut conn).unwrap();
        conn.execute_batch(
            "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms)
             VALUES (1, 'E1', 'a', 'jpg', 'image', 1000, 1, 1),
                    (2, 'E2', 'b', 'jpg', 'image', 2000, 2, 2);",
        )
        .unwrap();

        let make_row = |id: u32, model: &str| ItemExifRow {
            item_id: ItemId(id),
            file_mtime_ns: 100,
            file_size: 1000,
            has_exif: true,
            camera_make: Some("Sony".into()),
            camera_model: Some(model.into()),
            camera_label: None,
            lens_model: None,
            iso: Some(400),
            aperture: None,
            focal_length_mm: None,
            focal_length_35mm: None,
            exposure_secs: None,
            exposure_label: None,
            taken_at: None,
            gps_lat: None,
            gps_lon: None,
            gps_alt_m: None,
            gps_probed: true,
            indexed_at_ms: 500,
        };

        let tx = conn.transaction().unwrap();
        let written = upsert_item_exif_batch(
            &tx,
            &[
                make_row(1, "A7IV"),
                make_row(999, "DeletedCamera"),
                make_row(2, "A7CII"),
            ],
        )
        .expect("missing/deleted item must be skipped instead of raising FK error");
        tx.commit().unwrap();

        assert_eq!(written, 2);
        assert_eq!(
            get_item_exif(&conn, ItemId(1))
                .unwrap()
                .unwrap()
                .camera_model
                .as_deref(),
            Some("A7IV")
        );
        assert_eq!(get_item_exif(&conn, ItemId(999)).unwrap(), None);
        assert_eq!(
            get_item_exif(&conn, ItemId(2))
                .unwrap()
                .unwrap()
                .camera_model
                .as_deref(),
            Some("A7CII")
        );
    }
}
