//! Merge the latest Eagle item with the current catalog row under the same write lock.
//! The source JSON, including unknown fields, stays Eagle's. No private keys are added to it.

use super::*;

pub const EDIT_NAME: i64 = 1;
pub const EDIT_RATING: i64 = 2;
pub const EDIT_ANNOTATION: i64 = 4;
pub const EDIT_URL: i64 = 8;
pub const EDIT_TRASH: i64 = 16;
pub const EDIT_MISSING: i64 = 32;

/// Adopt by Eagle identity. Allocate new ids only after acquiring the write lock. Returns
/// how many entries were written: tombstoned ones are skipped (see [`write_adopted_chunk_in_tx`]).
pub fn write_adopted_items<T>(
    db: &mut PhoenixDb,
    entries: &[T],
    eagle_id_of: impl Fn(&T) -> &str,
    build: impl Fn(&T, ItemId) -> Item,
) -> Result<usize> {
    let mut count = 0;
    for chunk in entries.chunks(BATCH_CHUNK_SIZE) {
        let tx = db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage("begin adopt transaction"))?;
        write_adopted_chunk_inner(
            &tx,
            chunk,
            &eagle_id_of,
            None::<fn(&T) -> (Option<i64>, bool)>,
            &build,
            |_, _| {
                count += 1;
            },
        )?;
        tx.commit().map_err(storage("commit adopt transaction"))?;
    }
    Ok(count)
}

/// Stamp-aware Eagle adoption for CLI and daemon re-adoption: skips unchanged existing rows
/// (matching `lastModified`, matching trash state, no missing flag, and no pending relation
/// edits) in one indexed query with zero WAL writes, while returning the total non-tombstoned
/// items reconciled across all chunks.
pub fn write_adopted_eagle_items<T>(
    db: &mut PhoenixDb,
    entries: &[T],
    eagle_id_of: impl Fn(&T) -> &str,
    stamp_of: impl Fn(&T) -> (Option<i64>, bool),
    build: impl Fn(&T, ItemId) -> Item,
) -> Result<usize> {
    let mut count = 0;
    for chunk in entries.chunks(BATCH_CHUNK_SIZE) {
        let tx = db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage("begin adopt transaction"))?;
        let skipped = write_adopted_chunk_inner(
            &tx,
            chunk,
            &eagle_id_of,
            Some(&stamp_of),
            &build,
            |_, _| count += 1,
        )?;
        count += skipped;
        tx.commit().map_err(storage("commit adopt transaction"))?;
    }
    Ok(count)
}

/// Write one chunk in the caller's immediate transaction. Report the merged item and its
/// previous folder ids (None for an insertion) so desktop can refresh both sets of counts.
/// An Eagle id without a row is never inserted over a hard-delete tombstone, nor over a
/// reimportable one while Eagle still has the item in its trash. On error the caller must
/// roll back the chunk.
pub fn write_adopted_chunk_in_tx<T>(
    tx: &Transaction<'_>,
    entries: &[T],
    eagle_id_of: impl Fn(&T) -> &str,
    build: impl Fn(&T, ItemId) -> Item,
    written: impl FnMut(&Item, Option<&[FolderId]>),
) -> Result<()> {
    write_adopted_chunk_inner(
        tx,
        entries,
        eagle_id_of,
        None::<fn(&T) -> (Option<i64>, bool)>,
        build,
        written,
    )?;
    Ok(())
}

fn enter_importing_guard(tx: &Transaction<'_>, active: &mut bool) -> Result<()> {
    if !*active {
        tx.prepare_cached("INSERT INTO schema_meta(key,value) VALUES ('eagle_importing','1')")
            .and_then(|mut s| s.execute([]))
            .map_err(storage("begin incoming relation writes"))?;
        *active = true;
    }
    Ok(())
}

fn write_adopted_chunk_inner<T>(
    tx: &Transaction<'_>,
    entries: &[T],
    eagle_id_of: impl Fn(&T) -> &str,
    stamp_of: Option<impl Fn(&T) -> (Option<i64>, bool)>,
    build: impl Fn(&T, ItemId) -> Item,
    mut written: impl FnMut(&Item, Option<&[FolderId]>),
) -> Result<usize> {
    let mut importing_active = false;
    let mut unchanged_skipped = 0usize;
    let mut next_id = None;
    let mut tag_cache: HashMap<u32, String> = HashMap::new();
    let mut lookup = tx
        .prepare_cached(
            "SELECT id, suzaku_edited, trashed_at_ms IS NOT NULL,
                    CASE WHEN eagle_extra_json IS NOT NULL AND json_valid(eagle_extra_json)
                              AND json_type(eagle_extra_json, '$.lastModified') = 'integer'
                         THEN json_extract(eagle_extra_json, '$.lastModified')
                    END,
                    EXISTS(SELECT 1 FROM eagle_tag_edits WHERE item_id = items.id)
                      OR EXISTS(SELECT 1 FROM eagle_folder_edits WHERE item_id = items.id)
             FROM items WHERE eagle_id=?1",
        )
        .map_err(storage("prepare adopted item lookup"))?;
    let mut tombstone = tx
        .prepare_cached("SELECT reimportable FROM deleted_items WHERE eagle_id=?1")
        .map_err(storage("prepare tombstone lookup"))?;
    for entry in entries {
        let existing = lookup
            .query_row([eagle_id_of(entry)], |r| {
                Ok((
                    r.get::<_, u32>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            })
            .optional()
            .map_err(storage("look up adopted item"))?;
        if let Some((id, edited, stored_trashed, stored_lm, has_pending_rel)) = existing {
            if let Some(ref stamp_fn) = stamp_of {
                let (fresh_lm, incoming_deleted) = stamp_fn(entry);
                let trash_differs = edited & EDIT_TRASH == 0 && incoming_deleted != stored_trashed;
                if fresh_lm.is_some()
                    && fresh_lm == stored_lm
                    && !trash_differs
                    && edited & EDIT_MISSING == 0
                    && !has_pending_rel
                {
                    unchanged_skipped += 1;
                    continue;
                }
            }
            enter_importing_guard(tx, &mut importing_active)?;
            let mut item = build(entry, ItemId(id));
            let mask = merge_fields(tx, &mut item)?;
            let pending_tags = merge_tags(tx, &mut item)?;
            let (positions, pending_folders) = merge_folders(tx, &mut item)?;
            write_item_cached(tx, &item, true, Some(&mut tag_cache))?;
            for (folder, position) in &positions {
                tx.prepare_cached(
                    "UPDATE item_folders SET position=?3
                     WHERE item_id=?1 AND folder_id=?2 AND position != ?3",
                )
                .and_then(|mut s| s.execute((id, folder.0, position)))
                .map_err(storage("restore folder position"))?;
            }
            // Undo bits set by the import itself before another occurrence of this id.
            let target_mask = mask & !EDIT_MISSING;
            tx.prepare_cached(
                "UPDATE items SET suzaku_edited=?2 WHERE id=?1 AND suzaku_edited != ?2",
            )
            .and_then(|mut s| s.execute((id, target_mask)))
            .map_err(storage("restore edit mask"))?;
            // The rewrite queues nothing itself. A local edit Eagle has not seen yet must
            // stay queued for Sync to Eagle.
            if pending_tags || pending_folders {
                tx.prepare_cached(
                    "INSERT INTO eagle_dirty (item_id, at_ms)
                     VALUES (?1, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER))
                     ON CONFLICT(item_id) DO NOTHING",
                )
                .and_then(|mut s| s.execute([id]))
                .map_err(storage("keep local relation edits queued"))?;
            }
            let previous: Vec<_> = positions.into_iter().map(|(folder, _)| folder).collect();
            written(&item, Some(&previous));
        } else {
            let id = match next_id {
                Some(id) => id,
                None => next_free_item_id_in_tx(tx)?,
            };
            let item = build(entry, ItemId(id));
            let reimportable = tombstone
                .query_row([eagle_id_of(entry)], |r| r.get::<_, bool>(0))
                .optional()
                .map_err(storage("look up tombstone"))?;
            match reimportable {
                Some(false) => continue,
                Some(true) if item.trashed_at_ms.is_some() => continue,
                _ => {}
            }
            enter_importing_guard(tx, &mut importing_active)?;
            next_id = Some(id.checked_add(1).ok_or_else(|| {
                PhoenixError::Storage("item id space exhausted (u32::MAX)".into())
            })?);
            write_item_cached(tx, &item, false, Some(&mut tag_cache))?;
            written(&item, None);
        }
    }
    if importing_active {
        tx.prepare_cached("DELETE FROM schema_meta WHERE key='eagle_importing'")
            .and_then(|mut s| s.execute([]))
            .map_err(storage("finish incoming relation writes"))?;
    }
    Ok(unchanged_skipped)
}

/// The local relation edits of one item, split into those Eagle's list now agrees with
/// (deleted here: they expire) and those still pending, returned.
fn pending_edits(
    tx: &Transaction<'_>,
    table: &str,
    column: &str,
    item: ItemId,
    incoming: &HashSet<u32>,
) -> Result<HashMap<u32, bool>> {
    let rows: Vec<(u32, bool)> = tx
        .prepare_cached(&format!(
            "SELECT {column}, added FROM {table} WHERE item_id=?1"
        ))
        .and_then(|mut s| {
            s.query_map([item.0], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
        .map_err(storage("read relation edits"))?;
    let mut pending = HashMap::new();
    for (key, added) in rows {
        if added == incoming.contains(&key) {
            tx.prepare_cached(&format!(
                "DELETE FROM {table} WHERE item_id=?1 AND {column}=?2"
            ))
            .and_then(|mut s| s.execute((item.0, key)))
            .map_err(storage("expire relation edit"))?;
        } else {
            pending.insert(key, added);
        }
    }
    Ok(pending)
}

fn merge_fields(tx: &Transaction<'_>, item: &mut Item) -> Result<i64> {
    tx.prepare_cached(
        "SELECT suzaku_edited, name, rating, annotation, url, trashed_at_ms,
                favourite, seen, content_rating, blake3_hash, phash, thumbhash
         FROM items WHERE id=?1",
    )
    .and_then(|mut stmt| {
        stmt.query_row([item.id.0], |r| {
            let mask: i64 = r.get(0)?;
            if mask & EDIT_NAME != 0 {
                item.name = r.get(1)?;
            }
            if mask & EDIT_RATING != 0 {
                item.rating = r.get(2)?;
            }
            if mask & EDIT_ANNOTATION != 0 {
                item.annotation = r.get(3)?;
            }
            if mask & EDIT_URL != 0 {
                item.url = r.get(4)?;
            }
            // Mirror untouched trash/restore, keeping the original purge clock while trashed.
            let trash: Option<i64> = r.get(5)?;
            if mask & EDIT_TRASH != 0 {
                item.trashed_at_ms = trash;
            } else if item.trashed_at_ms.is_some() {
                item.trashed_at_ms = trash.or(item.trashed_at_ms);
            }
            item.favourite = r.get(6)?;
            item.seen = r.get(7)?;
            item.content_rating = ContentRating::from_str_or_unrated(&r.get::<_, String>(8)?);
            item.blake3_hash = r
                .get::<_, Option<Vec<u8>>>(9)?
                .and_then(|v| v.try_into().ok());
            item.phash = r.get::<_, Option<i64>>(10)?.map(|p| p as u64);
            item.thumbhash = r.get(11)?;
            Ok(mask)
        })
    })
    .map_err(storage("read adopted fields"))
}

/// Eagle's confirmed list wins, except where the user added or removed a tag Eagle has not
/// seen yet. Pending suggestions stay local; a tag Eagle confirms is confirmed here too.
/// Returns whether any local edit is still pending.
fn merge_tags(tx: &Transaction<'_>, item: &mut Item) -> Result<bool> {
    let mut existing: HashMap<_, _> = item_assignments(tx, item.id)?
        .into_iter()
        .map(|a| (a.tag_id, a))
        .collect();
    let incoming: HashSet<u32> = item.tags.iter().map(|a| a.tag_id.0).collect();
    let pending = pending_edits(tx, "eagle_tag_edits", "tag_id", item.id, &incoming)?;
    item.tags
        .retain(|a| pending.get(&a.tag_id.0) != Some(&false));
    for tag in &mut item.tags {
        // Keep local provenance for a tag both sides confirm.
        if let Some(old) = existing.remove(&tag.tag_id).filter(|old| !old.suggested) {
            *tag = old;
        }
    }
    item.tags.extend(
        existing
            .into_values()
            .filter(|a| a.suggested || pending.get(&a.tag_id.0) == Some(&true)),
    );
    item.tags.sort_by_key(|a| a.tag_id);
    Ok(!pending.is_empty())
}

/// Same rule for Eagle folders. Memberships of Suzaku-only folders always stay. Returns the
/// previous memberships with their positions and whether a local edit is still pending.
fn merge_folders(tx: &Transaction<'_>, item: &mut Item) -> Result<(Vec<(FolderId, i64)>, bool)> {
    let incoming: HashSet<u32> = item.folders.iter().map(|f| f.0).collect();
    let pending = pending_edits(tx, "eagle_folder_edits", "folder_id", item.id, &incoming)?;
    item.folders.retain(|f| pending.get(&f.0) != Some(&false));
    let mut stmt = tx
        .prepare_cached(
            "SELECT m.folder_id, m.position, f.eagle_id IS NULL
             FROM item_folders m JOIN folders f ON f.id=m.folder_id
             WHERE m.item_id=?1",
        )
        .map_err(storage("prepare folder memberships"))?;
    let rows = stmt
        .query_map([item.id.0], |r| {
            Ok((FolderId(r.get(0)?), r.get(1)?, r.get::<_, bool>(2)?))
        })
        .map_err(storage("read folder memberships"))?;
    let mut positions = Vec::new();
    for row in rows {
        let (folder, position, suzaku_only) = row.map_err(storage("read membership"))?;
        let local = suzaku_only || pending.get(&folder.0) == Some(&true);
        if local && !item.folders.contains(&folder) {
            item.folders.push(folder);
        }
        positions.push((folder, position));
    }
    Ok((positions, !pending.is_empty()))
}
