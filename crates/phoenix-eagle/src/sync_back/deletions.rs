//! A hard deletion removes the item row, including the version it was based
//! on. Compare that version before any writes and recheck the file at publish.

use super::*;

pub(super) struct Deletion {
    pub id: String,
    pub(super) digest: blake3::Hash,
    stamp: i64,
    pub already_deleted: bool,
}

pub(super) struct Selection {
    pub ready: Vec<Deletion>,
    pub deferred: Vec<(String, i64, i64)>,
}

/// Preserve exactly the skipped versions. Scanning from the oldest
/// conflict again would replay unrelated deletions that Eagle restored.
pub(super) fn save_deferred(
    tx: &rusqlite::Transaction<'_>,
    rows: &[(String, i64, i64)],
) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS eagle_sync_deferred_deletions (
             eagle_id TEXT PRIMARY KEY, item_id INTEGER NOT NULL, deleted_at_ms INTEGER NOT NULL
         ) WITHOUT ROWID;
         DELETE FROM eagle_sync_deferred_deletions;",
    )?;
    let mut insert = tx.prepare("INSERT INTO eagle_sync_deferred_deletions VALUES (?1,?2,?3)")?;
    for (id, item, deleted) in rows {
        insert.execute(rusqlite::params![id, item, deleted])?;
    }
    Ok(())
}

impl Deletion {
    /// A cancelled run may already have published the trash flag but not
    /// the timestamp index. Only resume this case with the original backup.
    pub fn publish(&self, root: &Path, backup: &BackupSet, now: i64) -> Result<i64> {
        let rel = relative_metadata(&self.id);
        let path = plain_child(root, &rel)?;
        if self.already_deleted {
            check_unchanged(&path, Some(self.digest))?;
            return Ok(self.stamp);
        }
        let (Value::Object(mut meta), digest) = read_json_with_digest(&path)? else {
            return Err(SyncError::Invalid(
                "Invalid metadata for a deleted item.".into(),
            ));
        };
        if digest != self.digest {
            return Err(SyncError::Invalid(
                "A deleted item's metadata changed during sync. Preview again.".into(),
            ));
        }
        backup.save(root, &rel)?;
        let stamp = next_stamp(self.stamp, now)?;
        meta.insert("isDeleted".into(), json!(true));
        meta.insert("deletedTime".into(), json!(now));
        meta.insert("lastModified".into(), json!(stamp));
        let bytes = json_bytes(&Value::Object(meta))?;
        check_unchanged(&path, Some(self.digest))?;
        write_atomic(&path, &bytes)?;
        Ok(stamp)
    }
}

fn relative_metadata(id: &str) -> PathBuf {
    PathBuf::from("images")
        .join(format!("{id}.info"))
        .join("metadata.json")
}

pub(super) fn preflight(
    conn: &rusqlite::Connection,
    root: &Path,
    opts: &SyncOptions,
    stamps: &Map<String, Value>,
    resumed: Option<&Path>,
    plan: &mut SyncPlan,
    cancel: &AtomicBool,
) -> Result<Selection> {
    let file_since = last_sync_ms(&opts.data_dir);
    let db_since = meta_value(conn, phoenix_db::maintenance::EAGLE_SYNC_BACK_WATERMARK_KEY)?
        .and_then(|v| v.trim().parse::<i64>().ok());
    let since = match (file_since, db_since) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => 0,
    };
    // A dry run against an older database must not install tracking tables.
    let have_versions: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='eagle_deleted_versions')",
        [], |r| r.get(0),
    )?;
    let (version, join) = if have_versions {
        (
            "v.stamp",
            "LEFT JOIN eagle_deleted_versions v ON v.eagle_id=d.eagle_id AND v.item_id=d.item_id",
        )
    } else {
        ("NULL", "")
    };
    let has_deferred: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='eagle_sync_deferred_deletions')",
        [], |r| r.get(0),
    )?;
    let deferred_clause = if has_deferred {
        "OR EXISTS(SELECT 1 FROM eagle_sync_deferred_deletions p
           WHERE p.eagle_id=d.eagle_id AND p.item_id=d.item_id AND p.deleted_at_ms=d.deleted_at_ms)"
    } else {
        ""
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT d.eagle_id, d.item_id, {version}, d.deleted_at_ms FROM deleted_items d {join}
         WHERE d.reimportable = 0 AND (d.deleted_at_ms >= ?1 {deferred_clause})
           AND NOT EXISTS (SELECT 1 FROM items WHERE items.eagle_id = d.eagle_id)
         ORDER BY d.eagle_id"
    ))?;
    let rows: Vec<(String, i64, Option<i64>, i64)> = stmt
        .query_map([since], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut ready = Vec::new();
    let mut deferred = Vec::new();
    for (id, item_id, known, deleted_at) in rows {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        if !is_plain_id(&id) {
            continue;
        }
        let rel = relative_metadata(&id);
        let path = plain_child(root, &rel)?;
        if !path.try_exists()? {
            continue;
        }
        let (Value::Object(meta), digest) = read_json_with_digest(&path)? else {
            return Err(SyncError::Invalid(
                "Invalid metadata for a deleted item.".into(),
            ));
        };
        if meta.get("id").and_then(Value::as_str) != Some(id.as_str()) {
            return Err(SyncError::Invalid(
                "The deleted item's ID no longer matches its metadata.".into(),
            ));
        }
        let valid = |stamp: &i64| (0..i64::MAX).contains(stamp);
        let file_stamp = meta
            .get("lastModified")
            .and_then(Value::as_i64)
            .filter(valid);
        if meta.get("isDeleted").and_then(Value::as_bool) == Some(true) {
            if let (Some(stamp), Some(dir)) = (file_stamp, resumed)
                && plain_child(dir, &Path::new("library").join(&rel))?.is_file()
            {
                ready.push(Deletion {
                    id,
                    digest,
                    stamp,
                    already_deleted: true,
                });
            }
            continue;
        }
        let planned = |field: &str| PlannedItem {
            item_id,
            eagle_id: id.clone(),
            name: str_of(&meta, "name").to_string(),
            fields: vec![field.into()],
        };
        if let Some(field) = unsupported_field(&meta, &[("isDeleted", None), ("deletedTime", None)])
        {
            plan.unreadable
                .push((id, format!("Unrecognized {field} in metadata.json.")));
            continue;
        }
        // In particular, deleting an upload that never reached Eagle must
        // never trash an unrelated file that happens to have the same ID.
        let (Some(known), Some(file)) = (known.filter(valid), file_stamp) else {
            plan.conflicts.push(planned(
                "Cannot verify the Eagle version of the deleted item.",
            ));
            continue;
        };
        let stamp = file.max(stamps.get(&id).and_then(Value::as_i64).unwrap_or(0));
        if file != known || stamp > known {
            let newer = plan.eagle_newer.get_or_insert_default();
            if newer.items < NEWER_CAP {
                newer.items += 1;
            } else {
                newer.capped = true;
            }
            plan.conflicting_deletions.push(planned("deleted"));
            if !plan.overwrite_conflicts {
                deferred.push((id.clone(), item_id, deleted_at));
                plan.conflicts.push(planned(
                    "The item changed in Eagle before the deletion was synced.",
                ));
                continue;
            }
        }
        plan.deleted_items.push(planned("deleted"));
        ready.push(Deletion {
            id,
            digest,
            stamp,
            already_deleted: false,
        });
    }
    Ok(Selection { ready, deferred })
}
