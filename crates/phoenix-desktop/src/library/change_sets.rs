//! Assistant change sets on the live library: every [`ChangeOp`] runs through the shared op log
//! ([`phoenix_db::op_log::OpLogRepository`]), so a change set is applied in one transaction with
//! each op's inverse recorded beside it, and undone in one transaction from those inverses. A
//! failing op rolls the whole change set back: nothing is half applied.
//!
//! The in-memory catalog is patched in place, like after every other desktop edit: right after
//! the commit, still under the writer mutex, the touched rows are read back and the commit is
//! sealed ([`LiveLibrary::seal_own_commit`]); the catalog then gets the same mutators the
//! desktop's own edits use. Reading the rows back (rather than replaying the ops) serves apply
//! and undo alike, since the op log keeps the inverses to itself. When another process committed
//! beside ours the seal fails and the catalog is left stale, to be rebuilt like after any
//! foreign write. The caller refreshes the visible rows (`DesktopState::refresh_after_change_set`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use phoenix_core::{ChangeOp, ChangeSet, ChangeSetId, FolderId, ItemId, PhoenixError, TagId};
use phoenix_db::PhoenixDb;
use phoenix_db::op_log::{OpLogRepository, OpOutcome};
use rusqlite::OptionalExtension;

use super::{LiveLibrary, WriteStamp, now_ms};
use crate::fast_catalog::{FastCatalog, TextField};

/// Device id stamped on the op-log entries of change sets the desktop applies.
pub const DESKTOP_DEVICE_ID: &str = "suzaku-desktop";

/// Actor recorded on change sets the desktop assistant applies. A paired phone may undo only
/// `mobile-assistant` change sets, so it can never revert these.
pub const DESKTOP_ASSISTANT_ACTOR: &str = "assistant";

/// How many fresh ids an apply tries when the id it drew is already recorded.
const ID_ATTEMPTS: u32 = 4;

/// Per-process counter that keeps two applies in the same millisecond apart.
static NEXT_CHANGE_SET_SEQ: AtomicU64 = AtomicU64::new(1);

/// A database id for a change set the desktop applies: the apply time in milliseconds times
/// 1,000 plus a per-process counter, the same scheme as the daemon's MCP ids. Proposal ids
/// (`9000 + n`) repeat across threads and sessions, and the op log refuses an id it has
/// already recorded.
pub fn allocate_change_set_id(now_ms: i64) -> ChangeSetId {
    let base = (now_ms.max(1) as u64).saturating_mul(1_000);
    let seq = NEXT_CHANGE_SET_SEQ.fetch_add(1, Ordering::Relaxed) % 1_000;
    ChangeSetId(base.saturating_add(seq))
}

/// Whether `err` is the op log refusing an id that is already recorded.
fn is_id_taken(err: &PhoenixError) -> bool {
    matches!(err, PhoenixError::InvalidInput(msg) if msg.contains("has already been recorded"))
}

/// What a committed change set (or its undo) left in the database for the catalog to mirror:
/// the final value of every field and membership its ops touch, read back after the commit.
/// Several ops on one field collapse to the value that stuck.
#[derive(Debug, Default)]
struct CatalogPatch {
    /// `modified_at_ms` per touched item, as the op log stamped it.
    modified: Vec<(ItemId, i64)>,
    ratings: Vec<(ItemId, u8)>,
    favourites: Vec<(ItemId, bool)>,
    seen: Vec<(ItemId, bool)>,
    names: Vec<(ItemId, String)>,
    notes: Vec<(ItemId, Option<String>)>,
    trashed: Vec<(ItemId, bool)>,
    /// `None`: no assignment; `Some(suggested)` otherwise.
    tags: Vec<(ItemId, TagId, Option<bool>)>,
    /// Whether the item is (directly) in the folder.
    folders: Vec<(ItemId, FolderId, bool)>,
}

impl CatalogPatch {
    /// Reads the patch for `ops` from the writer connection right after their commit.
    /// `SetContentRating` and the comment ops add nothing but their `modified_at_ms` stamp: the
    /// catalog indexes neither content ratings nor comments.
    fn read(
        conn: &rusqlite::Connection,
        ops: &[ChangeOp],
        modified: &[(ItemId, i64)],
    ) -> rusqlite::Result<Self> {
        let mut ratings = BTreeSet::new();
        let mut favourites = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut notes = BTreeSet::new();
        let mut trashed = BTreeSet::new();
        let mut tags = BTreeSet::new();
        let mut folders = BTreeSet::new();
        for op in ops {
            match op {
                ChangeOp::AddTag {
                    item_id, tag_id, ..
                }
                | ChangeOp::RemoveTag { item_id, tag_id }
                | ChangeOp::AcceptSuggestedTag { item_id, tag_id } => {
                    tags.insert((item_id.0, tag_id.0));
                }
                ChangeOp::AddToFolder { item_id, folder_id }
                | ChangeOp::RemoveFromFolder { item_id, folder_id } => {
                    folders.insert((item_id.0, folder_id.0));
                }
                ChangeOp::SetRating { item_id, .. } => {
                    ratings.insert(item_id.0);
                }
                // The catalog indexes neither content ratings nor comments (comment search is SQL).
                ChangeOp::SetContentRating { .. }
                | ChangeOp::UpsertComment { .. }
                | ChangeOp::DeleteComment { .. } => {}
                ChangeOp::SetFavourite { item_id, .. } => {
                    favourites.insert(item_id.0);
                }
                ChangeOp::SetSeen { item_id, .. } => {
                    seen.insert(item_id.0);
                }
                ChangeOp::SetAnnotation { item_id, .. } => {
                    notes.insert(item_id.0);
                }
                ChangeOp::RenameItem { item_id, .. } => {
                    names.insert(item_id.0);
                }
                ChangeOp::MoveToTrash { item_id } | ChangeOp::RestoreFromTrash { item_id } => {
                    trashed.insert(item_id.0);
                }
            }
        }
        let mut item = conn.prepare_cached(
            "SELECT rating, favourite, seen, name, annotation, trashed_at_ms IS NOT NULL
             FROM items WHERE id = ?1",
        )?;
        let mut row_of = |id: u32| {
            item.query_row([id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, i64>(2)? != 0,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, bool>(5)?,
                ))
            })
        };
        let mut patch = Self {
            modified: modified.to_vec(),
            ..Self::default()
        };
        for id in ratings {
            let rating = row_of(id)?.0.clamp(0, 5) as u8;
            patch.ratings.push((ItemId(id), rating));
        }
        for id in favourites {
            patch.favourites.push((ItemId(id), row_of(id)?.1));
        }
        for id in seen {
            patch.seen.push((ItemId(id), row_of(id)?.2));
        }
        for id in names {
            patch.names.push((ItemId(id), row_of(id)?.3));
        }
        for id in notes {
            patch.notes.push((ItemId(id), row_of(id)?.4));
        }
        for id in trashed {
            patch.trashed.push((ItemId(id), row_of(id)?.5));
        }
        let mut tag = conn
            .prepare_cached("SELECT suggested FROM item_tags WHERE item_id = ?1 AND tag_id = ?2")?;
        for (item_id, tag_id) in tags {
            let suggested = tag
                .query_row([item_id, tag_id], |r| r.get::<_, i64>(0))
                .optional()?
                .map(|v| v != 0);
            patch.tags.push((ItemId(item_id), TagId(tag_id), suggested));
        }
        let mut folder = conn
            .prepare_cached("SELECT 1 FROM item_folders WHERE item_id = ?1 AND folder_id = ?2")?;
        for (item_id, folder_id) in folders {
            let present = folder.exists([item_id, folder_id])?;
            patch
                .folders
                .push((ItemId(item_id), FolderId(folder_id), present));
        }
        Ok(patch)
    }

    /// Mirrors the patch onto `cat` with the mutators the desktop's own edits use. Items are
    /// grouped by their `modified_at_ms` stamp (the op log gives most of them the same one), so
    /// each permutation is repositioned once per stamp, not once per item.
    fn apply_to(&self, cat: &mut FastCatalog) {
        let stamp_of: std::collections::HashMap<ItemId, i64> =
            self.modified.iter().copied().collect();
        let by_stamp = |ids: &mut dyn Iterator<Item = ItemId>| {
            let mut groups: BTreeMap<i64, Vec<ItemId>> = BTreeMap::new();
            for id in ids {
                if let Some(stamp) = stamp_of.get(&id) {
                    groups.entry(*stamp).or_default().push(id);
                }
            }
            groups
        };

        let rating_of: std::collections::HashMap<ItemId, u8> =
            self.ratings.iter().copied().collect();
        for (stamp, ids) in by_stamp(&mut self.ratings.iter().map(|(id, _)| *id)) {
            let pairs: Vec<(ItemId, u8)> = ids.iter().map(|id| (*id, rating_of[id])).collect();
            cat.set_ratings_batch(&pairs, stamp);
        }
        for flag in [true, false] {
            let ids = pick(&self.favourites, flag);
            cat.set_favorite(&ids, flag);
            let ids = pick(&self.seen, flag);
            cat.set_seen(&ids, flag);
            let ids = pick(&self.trashed, flag);
            cat.set_trashed(&ids, flag);
        }
        for (kind, pairs) in [
            (
                TextField::Name,
                self.names
                    .iter()
                    .map(|(id, name)| (*id, Some(name.clone())))
                    .collect::<Vec<_>>(),
            ),
            (TextField::Note, self.notes.clone()),
        ] {
            let value_of: std::collections::HashMap<ItemId, Option<String>> =
                pairs.iter().cloned().collect();
            for (stamp, ids) in by_stamp(&mut pairs.iter().map(|(id, _)| *id)) {
                let batch: Vec<(ItemId, Option<String>)> =
                    ids.iter().map(|id| (*id, value_of[id].clone())).collect();
                cat.apply_text_batch(kind, &batch, stamp);
            }
        }

        // Confirmed and suggested assignments: clear every pair that is gone or (re)suggested,
        // then add back what is there. `add_tag` itself drops a suggestion it confirms.
        cat.remove_assignments(
            self.tags
                .iter()
                .filter(|(_, _, state)| *state != Some(false))
                .map(|(item, tag, _)| (*item, *tag)),
        );
        let mut confirmed: BTreeMap<TagId, Vec<ItemId>> = BTreeMap::new();
        for (item, tag, state) in &self.tags {
            match state {
                Some(false) => confirmed.entry(*tag).or_default().push(*item),
                Some(true) => cat.add_suggestion(*item, *tag),
                None => {}
            }
        }
        for (tag, items) in confirmed {
            cat.add_tag(&items, tag);
        }

        let mut added: BTreeMap<FolderId, Vec<ItemId>> = BTreeMap::new();
        let mut removed: BTreeMap<FolderId, Vec<ItemId>> = BTreeMap::new();
        for (item, folder, present) in &self.folders {
            let side = if *present { &mut added } else { &mut removed };
            side.entry(*folder).or_default().push(*item);
        }
        for (folder, items) in removed {
            cat.remove_from_folder(&items, folder);
        }
        for (folder, items) in added {
            cat.add_to_folder(&items, folder);
        }

        for (stamp, ids) in by_stamp(&mut self.modified.iter().map(|(id, _)| *id)) {
            cat.touch_modified(&ids, stamp);
        }
    }
}

/// The items of `pairs` whose flag is `flag`.
fn pick(pairs: &[(ItemId, bool)], flag: bool) -> Vec<ItemId> {
    pairs
        .iter()
        .filter(|(_, value)| *value == flag)
        .map(|(id, _)| *id)
        .collect()
}

impl LiveLibrary {
    /// Applies `proposal` atomically through the op log under a fresh id (see
    /// [`allocate_change_set_id`]), stamped now with [`DESKTOP_ASSISTANT_ACTOR`] and
    /// [`DESKTOP_DEVICE_ID`], and patches the catalog in place. Returns the change set as
    /// recorded (its new id and `Applied` state) with the outcome. On `Err` nothing was written.
    pub fn apply_change_set(
        &self,
        proposal: &ChangeSet,
    ) -> phoenix_core::Result<(ChangeSet, OpOutcome)> {
        match self.apply_change_set_with_actor_guarded(
            proposal,
            DESKTOP_ASSISTANT_ACTOR,
            |_, _| Ok(()),
        )? {
            Some(result) => Ok(result),
            None => Err(phoenix_core::PhoenixError::InvalidInput(
                "change set contains no operations".into(),
            )),
        }
    }

    /// Like [`Self::apply_change_set`], but records the caller-supplied `actor` and runs `filter`
    /// under the same writer DB lock immediately before `apply_and_stamp` so security invariants
    /// (such as password-locked folder checks) have zero TOCTOU window between validation and
    /// commit. Returns `Ok(None)` without writing anything when `filter` leaves `ops` empty.
    pub(crate) fn apply_change_set_with_actor_guarded<F>(
        &self,
        proposal: &ChangeSet,
        actor: &str,
        mut filter: F,
    ) -> phoenix_core::Result<Option<(ChangeSet, OpOutcome)>>
    where
        F: FnMut(&phoenix_db::PhoenixDb, &mut Vec<ChangeOp>) -> phoenix_core::Result<()>,
    {
        let mut recorded = proposal.clone();
        recorded.actor = actor.to_string();
        recorded.created_at_ms = now_ms();
        recorded.state = phoenix_core::ChangeSetState::Applied;
        let mut attempt = 0;
        let outcome = loop {
            recorded.id = allocate_change_set_id(recorded.created_at_ms);
            let mut db = self.lock_writer_ready()?;
            filter(&db, &mut recorded.ops)?;
            if recorded.ops.is_empty() {
                return Ok(None);
            }
            let stamp = self.stamp_before_own_transaction(&db);
            match db.apply_and_stamp(&recorded, DESKTOP_DEVICE_ID) {
                Ok(outcome) => {
                    let sealed = self.seal_change_set(&db, stamp, &recorded.ops, &outcome);
                    drop(db);
                    self.patch_catalog_after(sealed);
                    break outcome;
                }
                Err(e) if is_id_taken(&e) && attempt + 1 < ID_ATTEMPTS => attempt += 1,
                Err(e) => return Err(e),
            }
        };
        self.invalidate_covers_for_ops(&recorded.ops, &outcome);
        Ok(Some((recorded, outcome)))
    }

    /// Undoes the applied change set `change_set` (as [`Self::apply_change_set`] recorded it) in
    /// one transaction from the inverses the op log stored, and patches the catalog in place. On
    /// `Err` nothing was written.
    pub fn undo_change_set(&self, change_set: &ChangeSet) -> phoenix_core::Result<OpOutcome> {
        let mut db = self.lock_writer_ready()?;
        let stamp = self.stamp_before_own_transaction(&db);
        let outcome = db.undo_and_stamp(change_set.id, DESKTOP_DEVICE_ID)?;
        let sealed = self.seal_change_set(&db, stamp, &change_set.ops, &outcome);
        drop(db);
        self.patch_catalog_after(sealed);
        self.invalidate_covers_for_ops(&change_set.ops, &outcome);
        Ok(outcome)
    }

    /// Right after a change set's commit, under the writer mutex `db`: reads back what the
    /// catalog must mirror, then seals the commit (the rows are read first, so a foreign commit
    /// that could show in them fails the seal). The patch is `None` when the rows could not be
    /// read; the catalog is then left stale and rebuilt.
    fn seal_change_set(
        &self,
        db: &PhoenixDb,
        stamp: WriteStamp,
        ops: &[ChangeOp],
        outcome: &OpOutcome,
    ) -> (WriteStamp, Option<i64>, Option<CatalogPatch>) {
        let patch = CatalogPatch::read(db.conn(), ops, &outcome.modified).ok();
        let own_post_dv = self.seal_own_commit(db, stamp);
        (stamp, own_post_dv, patch)
    }

    /// Patches the catalog from [`Self::seal_change_set`]'s result (call it with the writer
    /// mutex released). Without a patch nothing is touched, so the catalog stays stale.
    fn patch_catalog_after(&self, sealed: (WriteStamp, Option<i64>, Option<CatalogPatch>)) {
        let (stamp, own_post_dv, patch) = sealed;
        if let Some(patch) = patch {
            self.patch_catalog_sealed(stamp, own_post_dv, |cat| patch.apply_to(cat));
        }
    }

    /// Drops the cached folder covers a change set may have changed: covers showing an edited
    /// item (trashed, restored, moved) and covers of the folders it filed items in or out of.
    fn invalidate_covers_for_ops(&self, ops: &[ChangeOp], outcome: &OpOutcome) {
        let items: Vec<ItemId> = outcome
            .modified
            .iter()
            .map(|(id, _)| *id)
            .chain(ops.iter().map(ChangeOp::item_id))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let folders: Vec<FolderId> = ops
            .iter()
            .filter_map(|op| match op {
                ChangeOp::AddToFolder { folder_id, .. }
                | ChangeOp::RemoveFromFolder { folder_id, .. } => Some(*folder_id),
                _ => None,
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        self.invalidate_folder_covers_for_items(&items);
        self.invalidate_folder_covers(&folders);
    }
}

#[cfg(test)]
impl LiveLibrary {
    /// Installs a catalog freshly built from the database file, stamped current.
    pub(crate) fn install_catalog_from_db_for_test(&self) {
        let conn = rusqlite::Connection::open(&self.db_path).expect("open");
        self.install_fresh_catalog_for_test(FastCatalog::build_from_conn(&conn).expect("build"));
    }

    /// `(catalog is fresh, a stale catalog is being held, rebuilds requested so far)`.
    pub(crate) fn catalog_health_for_test(&self) -> (bool, bool, u64) {
        (
            self.catalog_is_fresh(),
            self.foreign_commits.is_holding(),
            self.foreign_commits.rebuilds.load(Ordering::SeqCst),
        )
    }
}

/// Per item (`1..=7` of `seeded_library`): every column and membership a [`ChangeOp`] can change,
/// except the `modified_at_ms` stamps, read straight from the database file.
#[cfg(test)]
pub(crate) fn change_set_fingerprint(lib: &LiveLibrary) -> std::collections::HashMap<u32, String> {
    let conn = rusqlite::Connection::open(&lib.db_path).expect("open fingerprint connection");
    (1..=7u32)
        .map(|id| {
            let row: String = conn
                .query_row(
                    "SELECT name || '|' || rating || '|' || content_rating || '|' || favourite
                            || '|' || seen || '|' || COALESCE(annotation, '<none>') || '|'
                            || COALESCE(trashed_at_ms, '<live>')
                     FROM items WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .expect("item row");
            let tags: String = conn
                .query_row(
                    "SELECT COALESCE(group_concat(tag_id || ':' || suggested, ','), '')
                     FROM (SELECT tag_id, suggested FROM item_tags WHERE item_id = ?1
                           ORDER BY tag_id)",
                    [id],
                    |r| r.get(0),
                )
                .expect("tags");
            let folders: String = conn
                .query_row(
                    "SELECT COALESCE(group_concat(folder_id || '@' || position, ','), '')
                     FROM (SELECT folder_id, position FROM item_folders WHERE item_id = ?1
                           ORDER BY folder_id)",
                    [id],
                    |r| r.get(0),
                )
                .expect("folders");
            (id, format!("{row} tags[{tags}] folders[{folders}]"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use phoenix_core::{ChangeSetState, ContentRating, Provenance};

    use super::*;
    use crate::library::tests::seeded_library;

    fn change_set(ops: Vec<ChangeOp>) -> ChangeSet {
        ChangeSet {
            id: ChangeSetId(9001),
            summary: "test".to_string(),
            actor: "mobile-assistant".to_string(),
            created_at_ms: 1,
            state: ChangeSetState::Proposed,
            ops,
        }
    }

    /// Installs a catalog freshly built from the database, stamped current.
    fn install_fresh_catalog(lib: &LiveLibrary) {
        lib.install_catalog_from_db_for_test();
        assert!(lib.catalog_is_fresh());
    }

    /// Asserts the warm catalog is fresh and indexes exactly what a rebuild from the database
    /// would (empty relation bitmaps aside: a patch may leave an emptied one in place).
    fn assert_catalog_matches_db(lib: &LiveLibrary, step: &str) {
        assert!(lib.catalog_is_fresh(), "{step}: the catalog was left stale");
        let conn = rusqlite::Connection::open(&lib.db_path).expect("open");
        let fresh = FastCatalog::build_from_conn(&conn).expect("rebuild");
        let guard = lib.catalog.read().unwrap();
        let (_, cat) = guard.as_ref().expect("warm catalog");
        fn non_empty<K: Ord + Copy>(
            map: &std::collections::HashMap<K, roaring::RoaringBitmap>,
        ) -> BTreeMap<K, roaring::RoaringBitmap> {
            map.iter()
                .filter(|(_, bm)| !bm.is_empty())
                .map(|(k, bm)| (*k, bm.clone()))
                .collect()
        }
        assert_eq!(cat.ids, fresh.ids, "{step}: ids");
        assert_eq!(
            cat.modified_at_ms, fresh.modified_at_ms,
            "{step}: modified_at_ms"
        );
        assert_eq!(cat.rating, fresh.rating, "{step}: rating");
        assert_eq!(cat.by_rating, fresh.by_rating, "{step}: by_rating");
        assert_eq!(cat.name_lower, fresh.name_lower, "{step}: name_lower");
        assert_eq!(cat.has_note, fresh.has_note, "{step}: has_note");
        assert_eq!(cat.active, fresh.active, "{step}: active");
        assert_eq!(cat.trashed, fresh.trashed, "{step}: trashed");
        assert_eq!(cat.favorites, fresh.favorites, "{step}: favorites");
        assert_eq!(cat.unseen, fresh.unseen, "{step}: unseen");
        assert_eq!(cat.untagged, fresh.untagged, "{step}: untagged");
        assert_eq!(cat.unsorted, fresh.unsorted, "{step}: unsorted");
        assert_eq!(
            non_empty(&cat.by_tag),
            non_empty(&fresh.by_tag),
            "{step}: by_tag"
        );
        assert_eq!(
            non_empty(&cat.by_suggested_tag),
            non_empty(&fresh.by_suggested_tag),
            "{step}: by_suggested_tag"
        );
        assert_eq!(
            non_empty(&cat.by_folder_direct),
            non_empty(&fresh.by_folder_direct),
            "{step}: by_folder_direct"
        );
        assert_eq!(
            non_empty(&cat.by_folder_recursive),
            non_empty(&fresh.by_folder_recursive),
            "{step}: by_folder_recursive"
        );
        assert_eq!(
            cat.by_modified_desc, fresh.by_modified_desc,
            "{step}: by_modified_desc"
        );
        assert_eq!(
            cat.by_rating_desc, fresh.by_rating_desc,
            "{step}: by_rating_desc"
        );
        assert_eq!(cat.by_name_asc, fresh.by_name_asc, "{step}: by_name_asc");
    }

    fn change_set_row(lib: &LiveLibrary, id: ChangeSetId) -> (String, String) {
        let conn = rusqlite::Connection::open(&lib.db_path).expect("open");
        conn.query_row(
            "SELECT state, actor FROM change_sets WHERE id = ?1",
            [id.0 as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("change set row")
    }

    /// Every one of the 13 [`ChangeOp`] variants, each in its own change set: applying it
    /// changes its item, undoing it restores the item exactly, and after both the warm catalog
    /// is still fresh and indexes what a rebuild would.
    #[test]
    fn every_op_variant_is_applied_and_undone_through_the_op_log() {
        let (lib, dir) = seeded_library("change-set-variants");
        let kept = lib.add_tag(ItemId(1), "kept", 1).unwrap();
        let fresh = lib.add_tag(ItemId(6), "fresh", 1).unwrap();
        lib.insert_suggested_tag_for_test(ItemId(4), fresh);
        lib.move_to_trash(ItemId(7), 1).unwrap();
        let provenance = Provenance {
            source: "assistant".to_string(),
            updated_at_ms: 1,
            confidence_bps: None,
        };
        let variants = vec![
            ChangeOp::AddTag {
                item_id: ItemId(2),
                tag_id: fresh,
                suggested: false,
                provenance,
            },
            ChangeOp::RemoveTag {
                item_id: ItemId(1),
                tag_id: kept,
            },
            ChangeOp::AcceptSuggestedTag {
                item_id: ItemId(4),
                tag_id: fresh,
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(1),
                folder_id: FolderId(9),
            },
            ChangeOp::RemoveFromFolder {
                item_id: ItemId(6),
                folder_id: FolderId(8),
            },
            ChangeOp::SetRating {
                item_id: ItemId(3),
                rating: 4,
            },
            ChangeOp::SetContentRating {
                item_id: ItemId(3),
                rating: ContentRating::Explicit,
            },
            ChangeOp::SetFavourite {
                item_id: ItemId(4),
                favourite: true,
            },
            ChangeOp::SetSeen {
                item_id: ItemId(5),
                seen: true,
            },
            ChangeOp::SetAnnotation {
                item_id: ItemId(5),
                annotation: Some("a note".to_string()),
            },
            ChangeOp::RenameItem {
                item_id: ItemId(2),
                name: "renamed".to_string(),
            },
            ChangeOp::MoveToTrash { item_id: ItemId(3) },
            ChangeOp::RestoreFromTrash { item_id: ItemId(7) },
        ];
        assert_eq!(variants.len(), 13);
        install_fresh_catalog(&lib);
        for op in variants {
            let item = op.item_id().0;
            let before = change_set_fingerprint(&lib);
            let (recorded, outcome) = lib
                .apply_change_set(&change_set(vec![op.clone()]))
                .unwrap_or_else(|e| panic!("{op:?}: {e}"));
            assert_eq!(outcome.count, 1, "{op:?}");
            let applied = change_set_fingerprint(&lib);
            assert_ne!(before[&item], applied[&item], "{op:?} changed nothing");
            assert_catalog_matches_db(&lib, &format!("apply {op:?}"));
            assert_eq!(
                change_set_row(&lib, recorded.id),
                ("applied".to_string(), DESKTOP_ASSISTANT_ACTOR.to_string()),
                "{op:?}: recorded as the desktop assistant, never as the phone"
            );

            lib.undo_change_set(&recorded)
                .unwrap_or_else(|e| panic!("undo {op:?}: {e}"));
            assert_eq!(change_set_fingerprint(&lib), before, "undo of {op:?}");
            assert_catalog_matches_db(&lib, &format!("undo {op:?}"));
            assert_eq!(change_set_row(&lib, recorded.id).0, "undone");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failing_op_rolls_the_whole_change_set_back() {
        let (lib, dir) = seeded_library("change-set-atomic");
        let before = change_set_fingerprint(&lib);
        let result = lib.apply_change_set(&change_set(vec![
            ChangeOp::SetFavourite {
                item_id: ItemId(1),
                favourite: true,
            },
            ChangeOp::RemoveTag {
                item_id: ItemId(2),
                tag_id: TagId(424_242),
            },
        ]));
        assert!(result.is_err(), "an unknown tag fails the change set");
        assert_eq!(change_set_fingerprint(&lib), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_same_proposal_applies_again_under_a_new_id() {
        let (lib, dir) = seeded_library("change-set-ids");
        let proposal = change_set(vec![ChangeOp::SetSeen {
            item_id: ItemId(1),
            seen: true,
        }]);
        let (first, _) = lib.apply_change_set(&proposal).unwrap();
        lib.undo_change_set(&first).unwrap();
        let (second, _) = lib.apply_change_set(&proposal).unwrap();
        assert_ne!(first.id, second.id);
        assert_ne!(first.id, proposal.id);
        assert!(lib.undo_change_set(&first).is_err(), "already undone");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Several ops on the same fields in one change set: the catalog ends on the values that
    /// stuck, after the apply and after the undo.
    #[test]
    fn a_change_set_touching_one_field_twice_patches_the_final_value() {
        let (lib, dir) = seeded_library("change-set-twice");
        let tag = lib.add_tag(ItemId(2), "twice", 1).unwrap();
        install_fresh_catalog(&lib);
        let provenance = Provenance {
            source: "assistant".to_string(),
            updated_at_ms: 1,
            confidence_bps: None,
        };
        let (recorded, _) = lib
            .apply_change_set(&change_set(vec![
                ChangeOp::SetRating {
                    item_id: ItemId(1),
                    rating: 5,
                },
                ChangeOp::SetRating {
                    item_id: ItemId(1),
                    rating: 2,
                },
                ChangeOp::AddTag {
                    item_id: ItemId(2),
                    tag_id: tag,
                    suggested: true,
                    provenance: provenance.clone(),
                },
                ChangeOp::AddTag {
                    item_id: ItemId(3),
                    tag_id: tag,
                    suggested: true,
                    provenance,
                },
                ChangeOp::AcceptSuggestedTag {
                    item_id: ItemId(3),
                    tag_id: tag,
                },
                ChangeOp::AddToFolder {
                    item_id: ItemId(4),
                    folder_id: FolderId(9),
                },
                ChangeOp::RemoveFromFolder {
                    item_id: ItemId(4),
                    folder_id: FolderId(9),
                },
            ]))
            .unwrap();
        assert_catalog_matches_db(&lib, "apply");
        lib.undo_change_set(&recorded).unwrap();
        assert_catalog_matches_db(&lib, "undo");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The Assistant's live proposals (ratings, seen) keep a warm catalog warm: it is patched in
    /// place, stays ready, and no rebuild is requested, after the apply and after the undo.
    #[test]
    fn an_assistant_rating_and_seen_change_patches_the_catalog_in_place() {
        let (lib, dir) = seeded_library("change-set-catalog");
        install_fresh_catalog(&lib);
        let slot = |lib: &LiveLibrary, id: u32| {
            let guard = lib.catalog.read().unwrap();
            let (_, cat) = guard.as_ref().unwrap();
            let slot = cat.slot_of(id).unwrap();
            (cat.rating[slot as usize], !cat.unseen.contains(slot))
        };
        assert_eq!(slot(&lib, 1), (0, false));
        let (recorded, _) = lib
            .apply_change_set(&change_set(vec![
                ChangeOp::SetRating {
                    item_id: ItemId(1),
                    rating: 4,
                },
                ChangeOp::SetSeen {
                    item_id: ItemId(1),
                    seen: true,
                },
            ]))
            .unwrap();
        assert!(lib.catalog_is_fresh(), "patched, not left stale");
        assert!(lib.is_catalog_ready());
        assert!(!lib.foreign_commits.is_holding());
        assert_eq!(slot(&lib, 1), (4, true), "the catalog shows the change");
        assert_catalog_matches_db(&lib, "apply");

        lib.undo_change_set(&recorded).unwrap();
        assert!(lib.catalog_is_fresh());
        assert!(lib.is_catalog_ready());
        assert!(!lib.foreign_commits.is_holding());
        assert_eq!(slot(&lib, 1), (0, false), "the catalog shows the undo");
        assert_catalog_matches_db(&lib, "undo");
        assert_eq!(
            lib.foreign_commits.rebuilds.load(Ordering::SeqCst),
            0,
            "no rebuild was requested"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A commit by another connection right after ours: the catalog must not be stamped
    /// current over it, so it is left stale for a rebuild.
    #[test]
    fn a_foreign_commit_beside_a_change_set_leaves_the_catalog_stale() {
        let (lib, dir) = seeded_library("change-set-foreign");
        install_fresh_catalog(&lib);
        let db_path = lib.db_path.clone();
        crate::library::tests::set_commit_hook(move || {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute("UPDATE items SET rating = 3 WHERE id = 2", [])
                .unwrap();
        });
        let applied = lib.apply_change_set(&change_set(vec![ChangeOp::SetFavourite {
            item_id: ItemId(1),
            favourite: true,
        }]));
        crate::library::tests::clear_commit_hook();
        applied.unwrap();
        assert!(
            !lib.catalog_is_fresh(),
            "no query may read a catalog that misses the foreign write"
        );
        assert_eq!(lib.library_counts().favourites, 1, "counts see the write");
        let _ = std::fs::remove_dir_all(dir);
    }
}
