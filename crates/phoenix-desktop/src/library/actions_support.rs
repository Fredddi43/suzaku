//! Library plumbing of Actions (reusable multi-step workflows): the per-library list of saved
//! actions in `schema_meta`, lean reads that Action planning needs (names, extensions, folder
//! memberships) and single-transaction text-field batches. Writes only Suzaku's own database.

use std::collections::HashMap;

use phoenix_core::{FolderId, ItemId};
use rusqlite::params;

use super::{LiveLibrary, WriteStamp, now_ms, storage_err};
use crate::fast_catalog::TextField;
use crate::undo::StepCheck;

#[derive(Clone, Copy)]
struct RenameGuard<'a> {
    names: &'a [(ItemId, String)],
    check: &'a StepCheck,
}

/// Rows per `WHERE id IN (...)` statement. Far below SQLite's bound-parameter limit.
const IN_CHUNK: usize = 500;

/// Rows per transaction of a text batch (the lock is released between chunks).
pub(super) const TEXT_CHUNK: usize = 2_000;

/// `schema_meta` key of the saved Actions: a JSON array, one object per action.
pub const ACTIONS_META_KEY: &str = "actions_json";

/// What a rename pattern can read about one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameInfo {
    pub name: String,
    pub ext: String,
    pub created_at_ms: i64,
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

impl LiveLibrary {
    /// The saved Actions JSON (`None` when none were ever saved).
    pub fn load_actions_json(&self) -> Option<String> {
        self.aux()
            .conn()
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                [ACTIONS_META_KEY],
                |r| r.get::<_, String>(0),
            )
            .ok()
    }

    /// Persists the Actions JSON (an empty list removes the key).
    pub fn save_actions_json(&self, json: &str, empty: bool) -> phoenix_core::Result<()> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        if empty {
            tx.execute("DELETE FROM schema_meta WHERE key = ?1", [ACTIONS_META_KEY])
                .map_err(storage_err)?;
        } else {
            tx.execute(
                "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![ACTIONS_META_KEY, json],
            )
            .map_err(storage_err)?;
        }
        tx.commit().map_err(storage_err)?;
        drop(db);
        // Bookkeeping only (no item or folder row changed): keep the warm 1.5 M-item catalog
        // instead of letting the data-version bump force a full rebuild.
        self.with_catalog_mut(pre_dv, |_| {});
        Ok(())
    }

    /// Name, extension and creation time of `ids` (the inputs of a rename pattern).
    pub fn item_rename_info(&self, ids: &[ItemId]) -> HashMap<ItemId, RenameInfo> {
        let db = self.aux();
        let mut out = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(IN_CHUNK) {
            let sql = format!(
                "SELECT id, name, ext, created_at_ms FROM items WHERE id IN ({})",
                placeholders(chunk.len())
            );
            let Ok(mut stmt) = db.conn().prepare(&sql) else {
                continue;
            };
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter().map(|i| i.0)), |r| {
                Ok((
                    ItemId(r.get::<_, u32>(0)?),
                    RenameInfo {
                        name: r.get(1)?,
                        ext: r.get(2)?,
                        created_at_ms: r.get(3)?,
                    },
                ))
            });
            if let Ok(rows) = rows {
                out.extend(rows.flatten());
            }
        }
        out
    }

    /// Every `(item, folder)` membership of `ids`.
    pub fn folder_memberships(&self, ids: &[ItemId]) -> Vec<(ItemId, FolderId)> {
        let db = self.aux();
        let mut out = Vec::new();
        for chunk in ids.chunks(IN_CHUNK) {
            let sql = format!(
                "SELECT item_id, folder_id FROM item_folders WHERE item_id IN ({})",
                placeholders(chunk.len())
            );
            let Ok(mut stmt) = db.conn().prepare(&sql) else {
                continue;
            };
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter().map(|i| i.0)), |r| {
                Ok((ItemId(r.get::<_, u32>(0)?), FolderId(r.get::<_, u32>(1)?)))
            });
            if let Ok(rows) = rows {
                out.extend(rows.flatten());
            }
        }
        out
    }

    /// Current `(annotation, url)` values of `ids` on the read-only auxiliary connection.
    pub fn item_notes_and_urls(
        &self,
        ids: &[ItemId],
    ) -> HashMap<ItemId, (Option<String>, Option<String>)> {
        let db = self.aux();
        let mut out = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(IN_CHUNK) {
            let sql = format!(
                "SELECT id, annotation, url FROM items WHERE id IN ({})",
                placeholders(chunk.len())
            );
            let Ok(mut stmt) = db.conn().prepare(&sql) else {
                continue;
            };
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter().map(|i| i.0)), |r| {
                let note = r
                    .get::<_, Option<String>>(1)?
                    .filter(|s| !s.trim().is_empty());
                let url = r
                    .get::<_, Option<String>>(2)?
                    .filter(|s| !s.trim().is_empty());
                Ok((ItemId(r.get::<_, u32>(0)?), (note, url)))
            });
            if let Ok(rows) = rows {
                out.extend(rows.flatten());
            }
        }
        out
    }

    /// Per-item names, written in chunks (the database lock is released between them).
    pub fn set_names_batch(&self, pairs: &[(ItemId, String)]) -> phoenix_core::Result<()> {
        self.set_names_batch_partial(pairs).1
    }

    /// [`Self::set_names_batch`] that also says how many leading pairs were committed when a
    /// later chunk failed (a busy library): those rows are in the database and the catalog.
    pub fn set_names_batch_partial(
        &self,
        pairs: &[(ItemId, String)],
    ) -> (usize, phoenix_core::Result<()>) {
        self.write_names(pairs, None, false)
    }

    pub(crate) fn rename_preview(
        &self,
        pairs: &[(ItemId, String)],
        expected: &[(ItemId, String)],
        check: &StepCheck,
    ) -> (usize, phoenix_core::Result<()>) {
        self.write_names(
            pairs,
            Some(RenameGuard {
                names: expected,
                check,
            }),
            false,
        )
    }

    // A history entry moves between stacks as a unit. Unlike initial confirmation,
    // don't commit a prefix that would conflict with a retry of the same entry.
    pub(crate) fn rename_history(
        &self,
        pairs: &[(ItemId, String)],
        expected: &[(ItemId, String)],
        check: &StepCheck,
    ) -> (usize, phoenix_core::Result<()>) {
        self.write_names(
            pairs,
            Some(RenameGuard {
                names: expected,
                check,
            }),
            true,
        )
    }

    fn write_names(
        &self,
        pairs: &[(ItemId, String)],
        expected: Option<RenameGuard<'_>>,
        atomic: bool,
    ) -> (usize, phoenix_core::Result<()>) {
        let sql = if let Some(old) = expected {
            if !old.names.iter().map(|p| p.0).eq(pairs.iter().map(|p| p.0)) {
                return (
                    0,
                    Err(phoenix_core::PhoenixError::InvalidInput(
                        "Rename preview no longer matches selection".into(),
                    )),
                );
            }
            "UPDATE items SET name = ?1, modified_at_ms = ?3
             WHERE id = ?2 AND trashed_at_ms IS NULL AND name COLLATE BINARY = ?4"
        } else {
            "UPDATE items SET name = ?1, modified_at_ms = ?3 WHERE id = ?2"
        };
        let pairs: Vec<_> = pairs.iter().map(|(id, v)| (*id, Some(v.clone()))).collect();
        if atomic {
            self.set_text_batch_counting(
                TextField::Name,
                sql,
                &pairs,
                pairs.len(),
                &mut |_| {},
                expected,
            )
        } else {
            self.set_text_batch(TextField::Name, sql, &pairs, expected)
        }
    }

    /// Per-item notes (`None` clears), written in chunks.
    pub fn set_annotations_batch(
        &self,
        pairs: &[(ItemId, Option<String>)],
    ) -> phoenix_core::Result<()> {
        self.set_annotations_batch_partial(pairs).1
    }

    /// [`Self::set_annotations_batch`] that also says how many leading pairs were committed.
    pub fn set_annotations_batch_partial(
        &self,
        pairs: &[(ItemId, Option<String>)],
    ) -> (usize, phoenix_core::Result<()>) {
        self.set_text_batch(
            TextField::Note,
            "UPDATE items SET annotation = ?1, modified_at_ms = ?3 WHERE id = ?2",
            pairs,
            None,
        )
    }

    /// Per-item source URLs (`None` clears), written in chunks.
    pub fn set_urls_batch(&self, pairs: &[(ItemId, Option<String>)]) -> phoenix_core::Result<()> {
        self.set_urls_batch_partial(pairs).1
    }

    /// [`Self::set_urls_batch`] that also says how many leading pairs were committed.
    pub fn set_urls_batch_partial(
        &self,
        pairs: &[(ItemId, Option<String>)],
    ) -> (usize, phoenix_core::Result<()>) {
        self.set_text_batch(
            TextField::Url,
            "UPDATE items SET url = ?1, modified_at_ms = ?3 WHERE id = ?2",
            pairs,
            None,
        )
    }

    /// Writes `pairs` in transactions of [`TEXT_CHUNK`] rows so a huge batch never holds the
    /// database lock for its whole length (UI-thread reads and edits get in between), then
    /// patches the warm catalog in place instead of letting it be rebuilt. Returns how many
    /// leading pairs were committed with the outcome: a failure after the first chunk leaves
    /// those rows written (the caller must treat them as applied).
    fn set_text_batch(
        &self,
        kind: TextField,
        sql: &str,
        pairs: &[(ItemId, Option<String>)],
        expected: Option<RenameGuard<'_>>,
    ) -> (usize, phoenix_core::Result<()>) {
        let size = self
            .text_chunk_rows
            .load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(test)]
        let mut hook = |n: usize| {
            if let Some(f) = self
                .text_chunk_hook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
            {
                f(n);
            }
        };
        #[cfg(not(test))]
        let mut hook = |_: usize| {};
        self.set_text_batch_counting(kind, sql, pairs, size, &mut hook, expected)
    }

    /// [`Self::set_text_batch`] with the chunk size and a hook run (with no lock held) after each
    /// committed chunk, so tests can land a foreign commit between two chunks.
    ///
    /// The lock is released between chunks, so another connection (the daemon) can commit
    /// between them, or right after the last one (SQLite's lock goes at COMMIT). The writer
    /// connection's `data_version`, read when the first chunk's write lock was taken, moves for
    /// every such foreign commit; then the catalog (which only mirrors our own rows) is dropped
    /// and rebuilt rather than stamped as current.
    #[cfg(test)]
    pub(crate) fn set_text_batch_chunked(
        &self,
        kind: TextField,
        sql: &str,
        pairs: &[(ItemId, Option<String>)],
        chunk_size: usize,
        after_chunk: &mut dyn FnMut(usize),
    ) -> phoenix_core::Result<()> {
        self.set_text_batch_counting(kind, sql, pairs, chunk_size, after_chunk, None)
            .1
    }

    /// [`Self::set_text_batch_chunked`] that also returns how many leading pairs were committed.
    fn set_text_batch_counting(
        &self,
        kind: TextField,
        sql: &str,
        pairs: &[(ItemId, Option<String>)],
        chunk_size: usize,
        after_chunk: &mut dyn FnMut(usize),
        expected: Option<RenameGuard<'_>>,
    ) -> (usize, phoenix_core::Result<()>) {
        if pairs.is_empty() {
            return (0, Ok(()));
        }
        let mut stamps: Vec<i64> = Vec::new();
        let mut first_write: Option<WriteStamp> = None;
        let mut written = 0usize;
        let mut commits = 0u64;
        let mut result = Ok(());
        for (n, chunk) in pairs.chunks(chunk_size.max(1)).enumerate() {
            // A busy library stops the batch like a failed chunk: what earlier chunks wrote is
            // still patched into the catalog below.
            let mut db = match self.lock_writer_ready() {
                Ok(db) => db,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            let outcome = (|| {
                let (tx, write) = self.begin_write(db.conn_mut())?;
                first_write.get_or_insert(write);
                if let Some(guard) = expected {
                    let ids = chunk.iter().map(|(id, _)| *id).collect::<Vec<_>>();
                    Self::check_rename_items(&tx, &ids, guard.check)?;
                }
                // Even if a previous chunk was deleted while unlocked, stay past its cursor.
                let previous = stamps.last().copied().unwrap_or_default();
                let floor = previous.checked_add(1).ok_or_else(|| {
                    phoenix_core::PhoenixError::InvalidInput("Item timestamp out of range".into())
                })?;
                let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms().max(floor))?;
                {
                    let mut stmt = tx.prepare_cached(sql).map_err(storage_err)?;
                    for (offset, (id, value)) in chunk.iter().enumerate() {
                        if let Some(old) = expected {
                            let changed = stmt
                                .execute(params![
                                    value.as_deref(),
                                    id.0,
                                    stamp,
                                    old.names[written + offset].1
                                ])
                                .map_err(storage_err)?;
                            if changed != 1 {
                                return Err(phoenix_core::PhoenixError::InvalidInput(
                                    "An item changed or was removed. Reopen Rename to review the current names.".into()
                                ));
                            }
                        } else {
                            stmt.execute(params![value.as_deref(), id.0, stamp])
                                .map_err(storage_err)?;
                        }
                    }
                }
                tx.commit().map_err(storage_err)?;
                Ok(stamp)
            })();
            drop(db);
            match outcome {
                Ok(stamp) => {
                    stamps.push(stamp);
                    written += chunk.len();
                    commits += 1;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
            after_chunk(n);
        }
        // Patch what was written, even after a failed later chunk, so the catalog never
        // disagrees with the database. The first chunk's stamp covers the whole batch, but only
        // because it is checked twice over: the writer connection's `data_version` moves for
        // every other *process's* commit, and the writer-commit counter must have moved by
        // exactly our chunks, so a commit of another thread through this same connection (an
        // import, Empty Trash) that slipped in while the mutex was released between chunks
        // drops the catalog too. `with_catalog_mut` also drops it when any commit landed right
        // after our last one (SQLite's lock is released at COMMIT, not with the mutex), and
        // when another own write patched the catalog meanwhile.
        if let Some(first) = first_write {
            self.with_catalog_mut(first.spanning(commits), |cat| {
                cat.apply_text_batch_stamped(kind, &pairs[..written], |i| {
                    stamps[i / chunk_size.max(1)]
                });
            });
        }
        (written, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::{install_catalog, seeded_library};

    #[test]
    fn editing_a_renamed_row_between_pages_does_not_hide_it_from_sync() {
        let (lib, dir) = seeded_library("rename-edit-sync");
        let reader = rusqlite::Connection::open(&lib.db_path).unwrap();
        let future = now_ms() + 100_000;
        reader
            .execute("UPDATE items SET modified_at_ms=?1 WHERE id=1", [future])
            .unwrap();
        let pairs: Vec<_> = (1..=3)
            .rev()
            .map(|i| (ItemId(i), Some(format!("new{i}"))))
            .collect();
        let mut cursor = (future, 1_i64);
        lib.set_text_batch_chunked(
            TextField::Name,
            "UPDATE items SET name=?1, modified_at_ms=?3 WHERE id=?2",
            &pairs,
            2,
            &mut |n| {
                if n == 0 {
                    cursor = reader.query_row(
                        "SELECT modified_at_ms,id FROM items WHERE (modified_at_ms,id) > (?1,?2)
                         ORDER BY modified_at_ms,id LIMIT 1", cursor,
                         |r| Ok((r.get(0)?,r.get(1)?))).unwrap();
                    assert_eq!(cursor.1, 2);
                    lib.batch_set_rating(&[ItemId(3)], 4).unwrap();
                }
            },
        )
        .unwrap();
        let rows = reader.prepare(
            "SELECT id,name,rating,modified_at_ms FROM items WHERE (modified_at_ms,id) > (?1,?2)
             ORDER BY modified_at_ms,id").unwrap()
            .query_map(cursor,|r| Ok((r.get::<_,u32>(0)?, r.get::<_,String>(1)?, r.get::<_,u8>(2)?,r.get::<_,i64>(3)?)))
            .unwrap().collect::<Result<Vec<_>,_>>().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].0, rows[0].1.as_str(), rows[0].2), (3, "new3", 4));
        assert_eq!(rows[1].0, 1);
        assert!(cursor.0 < rows[0].3 && rows[0].3 < rows[1].3);
        install_catalog(&lib);
        lib.set_rating(ItemId(2), 5).unwrap();
        let last: i64 = reader
            .query_row("SELECT modified_at_ms FROM items WHERE id=2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(last > rows[1].3);
        lib.with_fresh_catalog(|cat| {
            assert_eq!(cat.modified_at_ms[cat.slot_of(2).unwrap() as usize], last);
        })
        .expect("single-item rating keeps catalog current");
        drop(reader);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn descending_rename_chunks_advance_sync_even_past_a_concurrent_edit() {
        for concurrent in [false, true] {
            let (lib, dir) = seeded_library("rename-sync");
            let reader = rusqlite::Connection::open(&lib.db_path).unwrap();
            let future = now_ms() + 100_000;
            reader
                .execute("UPDATE items SET modified_at_ms=?1 WHERE id=1", [future])
                .unwrap();
            install_catalog(&lib);
            let pairs: Vec<_> = (1..=3)
                .rev()
                .map(|id| (ItemId(id), Some(format!("new{id}"))))
                .collect();
            let mut cursor = (future, 1_i64);
            let mut first_stamp = 0;
            lib.set_text_batch_chunked(
                TextField::Name,
                "UPDATE items SET name=?1, modified_at_ms=?3 WHERE id=?2",
                &pairs,
                2,
                &mut |n| {
                    if n == 0 {
                        cursor = reader.query_row(
                            "SELECT modified_at_ms,id FROM items WHERE (modified_at_ms,id) > (?1,?2)
                             ORDER BY modified_at_ms,id LIMIT 1", cursor,
                             |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
                        assert_eq!(cursor.1, 2);
                        first_stamp = cursor.0;
                        if concurrent {
                            reader
                                .execute(
                                    "UPDATE items SET rating=4, modified_at_ms=?1 WHERE id=1",
                                    [first_stamp + 100],
                                )
                                .unwrap();
                        }
                    }
                },
            )
            .unwrap();
            let second: i64 = reader
                .query_row(
                    "SELECT modified_at_ms FROM items WHERE (modified_at_ms,id) > (?1,?2) AND id=1",
                    cursor,
                    |r| r.get(0),
                )
                .unwrap();
            assert!(second > first_stamp + if concurrent { 100 } else { 0 });
            if concurrent {
                assert_eq!(
                    reader
                        .query_row("SELECT rating FROM items WHERE id=1", [], |r| r
                            .get::<_, i64>(0))
                        .unwrap(),
                    4
                );
            } else {
                lib.with_fresh_catalog(|cat| {
                    for (id, stamp) in [(1, second), (2, first_stamp), (3, first_stamp)] {
                        assert_eq!(cat.modified_at_ms[cat.slot_of(id).unwrap() as usize], stamp);
                    }
                })
                .expect("catalog stays warm");
            }
            drop(reader);
            drop(lib);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
