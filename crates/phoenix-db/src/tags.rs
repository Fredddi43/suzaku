//! Tag & tag-group CRUD, provenance-preserving tag assignments, and suggested-tag acceptance.

use phoenix_core::{
    ItemId, PhoenixError, Provenance, Result, Tag, TagAssignment, TagGroup, TagGroupId, TagId,
    now_ms,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::PhoenixDb;

/// Rebuilds `items.tags_text` as the space-joined, name-sorted list of the item's current tags.
/// The `items_fts_au` trigger watches this column, so FTS5 stays in sync with the assignment.
pub fn rebuild_tags_text(conn: &Connection, item_id: ItemId) -> Result<()> {
    let mut stmt = conn
        .prepare(
            "SELECT t.name
               FROM item_tags it
               JOIN tags t ON t.id = it.tag_id
              WHERE it.item_id = ?1
           ORDER BY t.name",
        )
        .map_err(|e| PhoenixError::Storage(format!("prepare tags_text rebuild: {e}")))?;
    let names: Vec<String> = stmt
        .query_map([item_id.0], |row| row.get(0))
        .map_err(|e| PhoenixError::Storage(format!("read tags for item {}: {e}", item_id.0)))?
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| PhoenixError::Storage(format!("read tags for item {}: {e}", item_id.0)))?;
    conn.execute(
        "UPDATE items SET tags_text = ?1 WHERE id = ?2",
        params![names.join(" "), item_id.0],
    )
    .map_err(|e| PhoenixError::Storage(format!("refresh tags_text for item {}: {e}", item_id.0)))?;
    Ok(())
}

/// Publish a transaction's text and sync changes together. Each individual UPDATE that
/// touches FTS5 can force a flush at the next statement savepoint. Let FTS5 see the entire
/// batch as one statement, once per distinct item, including after undo. JSON array parameters
/// keep large tagger runs below SQLite's bound-variable limit.
pub fn finish_item_edits(
    tx: &Transaction<'_>,
    items: &[ItemId],
    tag_changes: &[ItemId],
) -> Result<Vec<(ItemId, i64)>> {
    let encode = |ids: &[ItemId]| {
        serde_json::to_string(ids)
            .map_err(|e| PhoenixError::Storage(format!("encode changed items: {e}")))
    };
    if !tag_changes.is_empty() {
        tx.execute(
            "UPDATE items SET tags_text = COALESCE((
                SELECT group_concat(name, ' ') FROM (
                    SELECT t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id
                    WHERE it.item_id = items.id ORDER BY t.name
                )
             ), '') WHERE id IN (SELECT value FROM json_each(?1))",
            [encode(tag_changes)?],
        )
        .map_err(|e| PhoenixError::Storage(format!("refresh tags_text batch: {e}")))?;
    }
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let stamp = crate::items::next_item_stamp(tx, now_ms())?;
    let mut stmt = tx
        .prepare_cached(
            "UPDATE items SET modified_at_ms = ?1
             WHERE id IN (SELECT value FROM json_each(?2)) RETURNING id, modified_at_ms",
        )
        .map_err(|e| PhoenixError::Storage(format!("prepare item timestamps: {e}")))?;
    stmt.query_map(params![stamp, encode(items)?], |row| {
        Ok((ItemId(row.get(0)?), row.get(1)?))
    })
    .and_then(|rows| rows.collect())
    .map_err(|e| PhoenixError::Storage(format!("stamp items: {e}")))
}

pub trait TagRepository {
    /// All tags, ordered by name ASC.
    fn list_tags(&self) -> Result<Vec<Tag>>;
    /// All tag groups, ordered by id ASC.
    fn list_tag_groups(&self) -> Result<Vec<TagGroup>>;
    /// Inserts a tag group or updates the existing group with the same name (upsert by name).
    /// Returns the group's id.
    fn upsert_tag_group(&mut self, group: &TagGroup) -> Result<TagGroupId>;
    /// Inserts a tag or updates the existing tag with the same name (upsert by name).
    /// Returns the tag's id.
    fn upsert_tag(&mut self, tag: &Tag) -> Result<TagId>;
    /// Assigns a tag to an item, preserving provenance: an AI suggestion never overwrites an
    /// existing user-confirmed tag. Refreshes `items.tags_text` on any change.
    fn assign_tag(&mut self, item_id: ItemId, assignment: &TagAssignment) -> Result<()>;
    /// Confirms a suggested tag: clears `suggested`, marks it as user provenance, and refreshes
    /// `items.tags_text`. No-op when the tag is already confirmed; errors when it is absent.
    fn accept_suggested_tag(&mut self, item_id: ItemId, tag_id: TagId) -> Result<()>;
    /// Detaches a tag from an item (rejecting a suggestion or removing a confirmed tag) and
    /// refreshes `items.tags_text`. Errors when the assignment is absent.
    fn reject_suggested_tag(&mut self, item_id: ItemId, tag_id: TagId) -> Result<()>;
    /// The item's tag assignments with provenance, ordered by tag id ASC.
    fn list_item_tags(&self, item_id: ItemId) -> Result<Vec<TagAssignment>>;
    /// Recomputes `items.tags_text` from the current assignments (e.g. after a bulk import).
    fn sync_item_tags_text(&mut self, item_id: ItemId) -> Result<()>;
}

impl TagRepository for PhoenixDb {
    fn list_tags(&self) -> Result<Vec<Tag>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT id, name, group_id, parent_id FROM tags ORDER BY name ASC")
            .map_err(|e| PhoenixError::Storage(format!("prepare list tags: {e}")))?;
        let tags = stmt
            .query_map([], |row| {
                let group_id: Option<i64> = row.get(2)?;
                let parent_id: Option<i64> = row.get(3)?;
                Ok(Tag {
                    id: TagId(row.get::<_, i64>(0)? as u32),
                    name: row.get(1)?,
                    group_id: group_id.map(|g| TagGroupId(g as u32)),
                    parent_id: parent_id.map(|p| TagId(p as u32)),
                })
            })
            .map_err(|e| PhoenixError::Storage(format!("query list tags: {e}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| PhoenixError::Storage(format!("read list tags: {e}")))?;
        Ok(tags)
    }

    fn list_tag_groups(&self) -> Result<Vec<TagGroup>> {
        let mut stmt = self
            .conn()
            .prepare(
                "SELECT id, name, color_hex, collapsed_by_default
                   FROM tag_groups
               ORDER BY id ASC",
            )
            .map_err(|e| PhoenixError::Storage(format!("prepare list tag groups: {e}")))?;
        let groups = stmt
            .query_map([], |row| {
                Ok(TagGroup {
                    id: TagGroupId(row.get::<_, i64>(0)? as u32),
                    name: row.get(1)?,
                    color_hex: row.get(2)?,
                    collapsed_by_default: row.get::<_, i64>(3)? != 0,
                })
            })
            .map_err(|e| PhoenixError::Storage(format!("query list tag groups: {e}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| PhoenixError::Storage(format!("read list tag groups: {e}")))?;
        Ok(groups)
    }

    fn upsert_tag_group(&mut self, group: &TagGroup) -> Result<TagGroupId> {
        let id: i64 = self
            .conn_mut()
            .query_row(
                "INSERT INTO tag_groups (name, color_hex, collapsed_by_default)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET
                     color_hex = excluded.color_hex,
                     collapsed_by_default = excluded.collapsed_by_default
                 RETURNING id",
                params![group.name, group.color_hex, group.collapsed_by_default],
                |row| row.get(0),
            )
            .map_err(|e| {
                PhoenixError::Storage(format!("upsert tag group `{}`: {e}", group.name))
            })?;
        Ok(TagGroupId(id as u32))
    }

    fn upsert_tag(&mut self, tag: &Tag) -> Result<TagId> {
        // Preserve any existing `parent_id` when a flat upsert (e.g. Eagle group re-adoption)
        // passes `parent_id: None`; explicit reparenting / promotion to root goes through
        // `manage::reparent_tag`.
        let id: i64 = self
            .conn_mut()
            .query_row(
                "INSERT INTO tags (name, group_id, parent_id)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET
                     group_id = excluded.group_id,
                     parent_id = COALESCE(excluded.parent_id, tags.parent_id)
                 RETURNING id",
                params![
                    tag.name,
                    tag.group_id.map(|g| g.0),
                    tag.parent_id.map(|p| p.0)
                ],
                |row| row.get(0),
            )
            .map_err(|e| PhoenixError::Storage(format!("upsert tag `{}`: {e}", tag.name)))?;
        Ok(TagId(id as u32))
    }

    fn assign_tag(&mut self, item_id: ItemId, assignment: &TagAssignment) -> Result<()> {
        let tx = self
            .conn_mut()
            .transaction()
            .map_err(|e| PhoenixError::Storage(format!("begin assign_tag tx: {e}")))?;

        let item_exists = tx
            .query_row("SELECT 1 FROM items WHERE id = ?1", [item_id.0], |_| Ok(()))
            .optional()
            .map_err(|e| PhoenixError::Storage(format!("check item {}: {e}", item_id.0)))?
            .is_some();
        if !item_exists {
            return Err(PhoenixError::NotFound(format!(
                "item {} not found",
                item_id.0
            )));
        }

        let tag_exists = tx
            .query_row(
                "SELECT 1 FROM tags WHERE id = ?1",
                [assignment.tag_id.0],
                |_| Ok(()),
            )
            .optional()
            .map_err(|e| PhoenixError::Storage(format!("check tag {}: {e}", assignment.tag_id.0)))?
            .is_some();
        if !tag_exists {
            return Err(PhoenixError::NotFound(format!(
                "tag {} not found",
                assignment.tag_id.0
            )));
        }

        let existing = tx
            .query_row(
                "SELECT suggested, source FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
                params![item_id.0, assignment.tag_id.0],
                |row| Ok((row.get::<_, i64>(0)? != 0, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| {
                PhoenixError::Storage(format!(
                    "read item_tags {}/{}: {e}",
                    item_id.0, assignment.tag_id.0
                ))
            })?;

        let changed = match existing {
            // New assignment.
            None => {
                tx.execute(
                    "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        item_id.0,
                        assignment.tag_id.0,
                        assignment.suggested,
                        assignment.provenance.source,
                        assignment.provenance.updated_at_ms,
                        assignment.provenance.confidence_bps
                    ],
                )
                .map_err(|e| {
                    PhoenixError::Storage(format!("insert item_tags: {e}"))
                })?;
                true
            }
            // Provenance preservation: a suggestion never overwrites a confirmed tag.
            Some((false, _)) if assignment.suggested => false,
            // A user action (re)assigns the tag: the user takes ownership, so provenance is
            // refreshed and model confidence is cleared.
            Some((false, _)) if assignment.provenance.source == "user" => {
                tx.execute(
                    "UPDATE item_tags
                        SET source = ?1, updated_at_ms = ?2, confidence_bps = NULL
                      WHERE item_id = ?3 AND tag_id = ?4",
                    params![
                        assignment.provenance.source,
                        assignment.provenance.updated_at_ms,
                        item_id.0,
                        assignment.tag_id.0
                    ],
                )
                .map_err(|e| PhoenixError::Storage(format!("update item_tags: {e}")))?;
                true
            }
            // Provenance preservation: a non-user write (e.g. AI auto-accept) must not rewrite
            // an existing user-confirmed tag, or the user's confirmation would be attributed to
            // the model and lost from "revert everything model X did" queries.
            Some((false, existing_source)) if existing_source == "user" => false,
            // Confirmed non-user tag updated by the same kind of actor (e.g. AI auto-accept):
            // refresh provenance and keep the supplied model confidence.
            Some((false, _)) => {
                tx.execute(
                    "UPDATE item_tags
                        SET source = ?1, updated_at_ms = ?2, confidence_bps = ?3
                      WHERE item_id = ?4 AND tag_id = ?5",
                    params![
                        assignment.provenance.source,
                        assignment.provenance.updated_at_ms,
                        assignment.provenance.confidence_bps,
                        item_id.0,
                        assignment.tag_id.0
                    ],
                )
                .map_err(|e| PhoenixError::Storage(format!("update item_tags: {e}")))?;
                true
            }
            // The user confirms an existing suggestion: clear model confidence.
            Some((true, _)) if !assignment.suggested && assignment.provenance.source == "user" => {
                tx.execute(
                    "UPDATE item_tags
                        SET suggested = 0, source = ?1, updated_at_ms = ?2, confidence_bps = NULL
                      WHERE item_id = ?3 AND tag_id = ?4",
                    params![
                        assignment.provenance.source,
                        assignment.provenance.updated_at_ms,
                        item_id.0,
                        assignment.tag_id.0
                    ],
                )
                .map_err(|e| PhoenixError::Storage(format!("confirm item_tags: {e}")))?;
                true
            }
            // A non-user confirmation (e.g. AI auto-accept) keeps the supplied confidence.
            Some((true, _)) if !assignment.suggested => {
                tx.execute(
                    "UPDATE item_tags
                        SET suggested = 0, source = ?1, updated_at_ms = ?2, confidence_bps = ?3
                      WHERE item_id = ?4 AND tag_id = ?5",
                    params![
                        assignment.provenance.source,
                        assignment.provenance.updated_at_ms,
                        assignment.provenance.confidence_bps,
                        item_id.0,
                        assignment.tag_id.0
                    ],
                )
                .map_err(|e| PhoenixError::Storage(format!("confirm item_tags: {e}")))?;
                true
            }
            // Newer AI output replaces the earlier suggestion.
            Some((true, _)) => {
                tx.execute(
                    "UPDATE item_tags
                        SET source = ?1, updated_at_ms = ?2, confidence_bps = ?3
                      WHERE item_id = ?4 AND tag_id = ?5",
                    params![
                        assignment.provenance.source,
                        assignment.provenance.updated_at_ms,
                        assignment.provenance.confidence_bps,
                        item_id.0,
                        assignment.tag_id.0
                    ],
                )
                .map_err(|e| PhoenixError::Storage(format!("update suggested item_tags: {e}")))?;
                true
            }
        };

        if changed {
            rebuild_tags_text(&tx, item_id)?;
        }

        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit assign_tag tx: {e}")))?;
        Ok(())
    }

    fn accept_suggested_tag(&mut self, item_id: ItemId, tag_id: TagId) -> Result<()> {
        let tx = self
            .conn_mut()
            .transaction()
            .map_err(|e| PhoenixError::Storage(format!("begin accept_suggested_tag tx: {e}")))?;

        let confirmed = tx
            .execute(
                "UPDATE item_tags
                    SET suggested = 0, source = 'user', updated_at_ms = ?1, confidence_bps = NULL
                  WHERE item_id = ?2 AND tag_id = ?3 AND suggested = 1",
                params![now_ms(), item_id.0, tag_id.0],
            )
            .map_err(|e| {
                PhoenixError::Storage(format!(
                    "accept suggested tag {}/{}: {e}",
                    item_id.0, tag_id.0
                ))
            })?;

        if confirmed == 0 {
            let exists = tx
                .query_row(
                    "SELECT 1 FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
                    params![item_id.0, tag_id.0],
                    |_| Ok(()),
                )
                .optional()
                .map_err(|e| {
                    PhoenixError::Storage(format!(
                        "check item_tags {}/{}: {e}",
                        item_id.0, tag_id.0
                    ))
                })?
                .is_some();
            if !exists {
                return Err(PhoenixError::NotFound(format!(
                    "tag {} not assigned to item {}",
                    tag_id.0, item_id.0
                )));
            }
            // Already confirmed; nothing to refresh.
        } else {
            rebuild_tags_text(&tx, item_id)?;
        }

        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit accept_suggested_tag tx: {e}")))?;
        Ok(())
    }

    fn reject_suggested_tag(&mut self, item_id: ItemId, tag_id: TagId) -> Result<()> {
        let tx = self
            .conn_mut()
            .transaction()
            .map_err(|e| PhoenixError::Storage(format!("begin reject_suggested_tag tx: {e}")))?;

        let deleted = tx
            .execute(
                "DELETE FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
                params![item_id.0, tag_id.0],
            )
            .map_err(|e| {
                PhoenixError::Storage(format!("reject tag {}/{}: {e}", item_id.0, tag_id.0))
            })?;

        if deleted == 0 {
            return Err(PhoenixError::NotFound(format!(
                "tag {} not assigned to item {}",
                tag_id.0, item_id.0
            )));
        }

        rebuild_tags_text(&tx, item_id)?;
        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit reject_suggested_tag tx: {e}")))?;
        Ok(())
    }

    fn list_item_tags(&self, item_id: ItemId) -> Result<Vec<TagAssignment>> {
        let mut stmt = self
            .conn()
            .prepare(
                "SELECT tag_id, suggested, source, updated_at_ms, confidence_bps
                   FROM item_tags
                  WHERE item_id = ?1
               ORDER BY tag_id ASC",
            )
            .map_err(|e| PhoenixError::Storage(format!("prepare list item_tags: {e}")))?;
        let assignments = stmt
            .query_map([item_id.0], |row| {
                Ok(TagAssignment {
                    tag_id: TagId(row.get::<_, i64>(0)? as u32),
                    suggested: row.get::<_, i64>(1)? != 0,
                    provenance: Provenance {
                        source: row.get(2)?,
                        updated_at_ms: row.get(3)?,
                        confidence_bps: row.get(4)?,
                    },
                })
            })
            .map_err(|e| PhoenixError::Storage(format!("query list item_tags {}: {e}", item_id.0)))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| {
                PhoenixError::Storage(format!("read list item_tags {}: {e}", item_id.0))
            })?;
        Ok(assignments)
    }

    fn sync_item_tags_text(&mut self, item_id: ItemId) -> Result<()> {
        let exists = self
            .conn()
            .query_row("SELECT 1 FROM items WHERE id = ?1", [item_id.0], |_| Ok(()))
            .optional()
            .map_err(|e| PhoenixError::Storage(format!("check item {}: {e}", item_id.0)))?
            .is_some();
        if !exists {
            return Err(PhoenixError::NotFound(format!(
                "item {} not found",
                item_id.0
            )));
        }

        let tx = self
            .conn_mut()
            .transaction()
            .map_err(|e| PhoenixError::Storage(format!("begin sync_item_tags_text tx: {e}")))?;
        rebuild_tags_text(&tx, item_id)?;
        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit sync_item_tags_text tx: {e}")))?;
        Ok(())
    }
}

/// Returns the tag subtree rooted at `root`: the root tag itself and every tag transitively below
/// it, ordered by id.
///
/// Cycle-safe: the recursive CTE uses `UNION` (set semantics), so a row already visited is never
/// added again and a cyclic `parent_id` graph terminates.
pub fn list_descendant_tag_ids(db: &PhoenixDb, root: TagId) -> Result<Vec<TagId>> {
    list_descendant_tag_ids_in_conn(db.conn(), root)
}

/// Connection-level variant of [`list_descendant_tag_ids`] for callers inside a transaction.
pub fn list_descendant_tag_ids_in_conn(conn: &Connection, root: TagId) -> Result<Vec<TagId>> {
    const SQL: &str = "
        WITH RECURSIVE subtree(id) AS (
            SELECT id FROM tags WHERE id = ?1
            UNION
            SELECT t.id FROM tags t JOIN subtree s ON t.parent_id = s.id
        )
        SELECT id FROM subtree ORDER BY id";

    let mut stmt = conn
        .prepare_cached(SQL)
        .map_err(|e| PhoenixError::Storage(format!("prepare tag descendant CTE: {e}")))?;
    let rows = stmt
        .query_map(params![i64::from(root.0)], |row| row.get::<_, i64>(0))
        .map_err(|e| PhoenixError::Storage(format!("query tag descendant CTE: {e}")))?;
    let mut ids = Vec::new();
    for row in rows {
        let id =
            row.map_err(|e| PhoenixError::Storage(format!("read tag descendant CTE row: {e}")))?;
        let raw = u32::try_from(id)
            .map_err(|_| PhoenixError::Storage(format!("tag id out of range: {id}")))?;
        ids.push(TagId(raw));
    }
    Ok(ids)
}

/// Returns all distinct tag ids in the subtrees rooted at `roots` (including `roots` themselves),
/// sorted ascending. Cycle-safe via `UNION`.
pub fn list_descendant_tag_ids_for_roots(conn: &Connection, roots: &[i64]) -> Result<Vec<i64>> {
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let encoded = serde_json::to_string(roots)
        .map_err(|e| PhoenixError::Storage(format!("encode root tag ids: {e}")))?;
    const SQL: &str = "
        WITH RECURSIVE subtree(id) AS (
            SELECT t.id FROM tags t WHERE t.id IN (SELECT value FROM json_each(?1))
            UNION
            SELECT t.id FROM tags t JOIN subtree s ON t.parent_id = s.id
        )
        SELECT id FROM subtree ORDER BY id";
    let mut stmt = conn.prepare_cached(SQL).map_err(|e| {
        PhoenixError::Storage(format!("prepare multi-root tag descendant CTE: {e}"))
    })?;
    let rows = stmt
        .query_map([encoded], |row| row.get::<_, i64>(0))
        .map_err(|e| PhoenixError::Storage(format!("query multi-root tag descendant CTE: {e}")))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| PhoenixError::Storage(format!("read multi-root tag descendant CTE: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhoenixDb;

    const AI_SOURCE: &str = "ai:wd3-v1";

    fn open_db() -> PhoenixDb {
        PhoenixDb::open_in_memory().expect("open in-memory db")
    }

    fn insert_item(db: &PhoenixDb, id: u32, name: &str) {
        db.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                 VALUES (?1, ?2, ?3, 'jpg', 'image', 0, 0)",
                params![id, format!("EAGLE{id:06}"), name],
            )
            .expect("insert item");
    }

    fn user(updated_at_ms: i64) -> TagAssignment {
        TagAssignment {
            tag_id: TagId(0), // replaced by callers
            suggested: false,
            provenance: Provenance {
                source: "user".into(),
                updated_at_ms,
                confidence_bps: None,
            },
        }
    }

    fn ai(tag_id: TagId, updated_at_ms: i64, confidence_bps: u16) -> TagAssignment {
        TagAssignment {
            tag_id,
            suggested: true,
            provenance: Provenance {
                source: AI_SOURCE.into(),
                updated_at_ms,
                confidence_bps: Some(confidence_bps),
            },
        }
    }

    fn tags_text(db: &PhoenixDb, item_id: u32) -> String {
        db.conn()
            .query_row(
                "SELECT tags_text FROM items WHERE id = ?1",
                [item_id],
                |row| row.get(0),
            )
            .expect("read tags_text")
    }

    fn fts_matches(db: &PhoenixDb, term: &str) -> bool {
        db.conn()
            .query_row(
                "SELECT 1 FROM items_fts WHERE items_fts MATCH ?1",
                [term],
                |_| Ok(()),
            )
            .optional()
            .expect("fts query")
            .is_some()
    }

    #[test]
    fn list_tags_orders_by_name_and_keeps_group_link() {
        let mut db = open_db();
        let group_id = db
            .upsert_tag_group(&TagGroup {
                id: TagGroupId(0),
                name: "subject".into(),
                color_hex: "#14b8a6".into(),
                collapsed_by_default: true,
            })
            .expect("upsert group");
        let zeta = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "zeta".into(),
                group_id: Some(group_id),
                parent_id: None,
            })
            .expect("upsert zeta");
        let alpha = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "alpha".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert alpha");
        let mid = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "mid".into(),
                group_id: Some(group_id),
                parent_id: None,
            })
            .expect("upsert mid");

        let tags = db.list_tags().expect("list tags");
        let names: Vec<&str> = tags.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["alpha", "mid", "zeta"]);
        assert_eq!(tags[0].id, alpha);
        assert_eq!(tags[1].id, mid);
        assert_eq!(tags[2].id, zeta);
        assert_eq!(tags[1].group_id, Some(group_id));
    }

    #[test]
    fn list_tag_groups_orders_by_id_and_upsert_updates_in_place() {
        let mut db = open_db();
        let id = db
            .upsert_tag_group(&TagGroup {
                id: TagGroupId(0),
                name: "characters".into(),
                color_hex: "#8b5cf6".into(),
                collapsed_by_default: false,
            })
            .expect("upsert characters");
        db.upsert_tag_group(&TagGroup {
            id: TagGroupId(0),
            name: "locations".into(),
            color_hex: "#06b6d4".into(),
            collapsed_by_default: true,
        })
        .expect("upsert locations");

        // Updating an existing group by name keeps its id.
        let again = db
            .upsert_tag_group(&TagGroup {
                id: TagGroupId(0),
                name: "characters".into(),
                color_hex: "#ec4899".into(),
                collapsed_by_default: true,
            })
            .expect("re-upsert characters");
        assert_eq!(again, id);

        let groups = db.list_tag_groups().expect("list groups");
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].name, "characters");
        assert_eq!(groups[0].color_hex, "#ec4899");
        assert!(groups[0].collapsed_by_default);
        assert_eq!(groups[1].name, "locations");
        assert_eq!(groups[1].id, TagGroupId(id.0 + 1));
    }

    #[test]
    fn ai_suggestion_never_overwrites_confirmed_user_tag() {
        let mut db = open_db();
        insert_item(&db, 1, "whiskers");
        let tag_id = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "cat".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert cat");
        let user_at = 1_000;
        let mut confirmed = user(user_at);
        confirmed.tag_id = tag_id;
        db.assign_tag(ItemId(1), &confirmed).expect("user assigns");
        assert_eq!(tags_text(&db, 1), "cat");
        assert!(fts_matches(&db, "cat"));

        // The AI suggestion arrives afterwards and must not displace the user tag.
        db.assign_tag(ItemId(1), &ai(tag_id, 2_000, 9_500))
            .expect("ai assigns");

        // Nor may an AI auto-accept (a confirmed non-user write) rewrite the user's
        // confirmation or its provenance.
        let mut auto_accept = ai(tag_id, 3_000, 9_500);
        auto_accept.suggested = false;
        db.assign_tag(ItemId(1), &auto_accept)
            .expect("ai auto-accepts");

        let assigned = db.list_item_tags(ItemId(1)).expect("list item tags");
        assert_eq!(assigned.len(), 1);
        assert!(!assigned[0].suggested);
        assert_eq!(assigned[0].provenance.source, "user");
        assert_eq!(assigned[0].provenance.updated_at_ms, user_at);
        assert_eq!(assigned[0].provenance.confidence_bps, None);
        assert_eq!(tags_text(&db, 1), "cat");
        assert!(fts_matches(&db, "cat"));
    }

    #[test]
    fn confirmed_ai_assignment_keeps_model_confidence() {
        let mut db = open_db();
        insert_item(&db, 1, "bloom");
        let tag_id = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "flower".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert flower");

        // Auto-accept path: an AI confirmation upgrades the suggestion and keeps confidence.
        db.assign_tag(ItemId(1), &ai(tag_id, 100, 9_500))
            .expect("ai suggests");
        let mut confirmed_ai = ai(tag_id, 200, 9_500);
        confirmed_ai.suggested = false;
        db.assign_tag(ItemId(1), &confirmed_ai)
            .expect("ai confirms");

        let mut assigned = db.list_item_tags(ItemId(1)).expect("list item tags");
        assert_eq!(assigned.len(), 1);
        assert!(!assigned[0].suggested);
        assert_eq!(assigned[0].provenance.source, AI_SOURCE);
        assert_eq!(assigned[0].provenance.confidence_bps, Some(9_500));

        // Reassigning the identical confirmed AI assignment preserves the score.
        db.assign_tag(ItemId(1), &confirmed_ai)
            .expect("ai re-confirms");
        assigned = db.list_item_tags(ItemId(1)).expect("list item tags");
        assert_eq!(assigned[0].provenance.updated_at_ms, 200);
        assert_eq!(assigned[0].provenance.confidence_bps, Some(9_500));

        // A user reaffirmation clears the model confidence.
        let mut confirmed_user = user(300);
        confirmed_user.tag_id = tag_id;
        db.assign_tag(ItemId(1), &confirmed_user)
            .expect("user reaffirms");
        assigned = db.list_item_tags(ItemId(1)).expect("list item tags");
        assert_eq!(assigned[0].provenance.source, "user");
        assert_eq!(assigned[0].provenance.confidence_bps, None);
    }

    #[test]
    fn suggested_tag_is_listed_and_refreshed_into_fts() {
        let mut db = open_db();
        insert_item(&db, 1, "night sky");
        let tag_id = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "neon".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert neon");
        let at = 500;
        db.assign_tag(ItemId(1), &ai(tag_id, at, 8_800))
            .expect("ai assigns");

        let assigned = db.list_item_tags(ItemId(1)).expect("list item tags");
        assert_eq!(assigned.len(), 1);
        assert!(assigned[0].suggested);
        assert_eq!(assigned[0].provenance.source, AI_SOURCE);
        assert_eq!(assigned[0].provenance.updated_at_ms, at);
        assert_eq!(assigned[0].provenance.confidence_bps, Some(8_800));
        assert_eq!(tags_text(&db, 1), "neon");
        assert!(fts_matches(&db, "neon"));
        assert!(fts_matches(&db, "sky"));
    }

    #[test]
    fn accepting_suggested_tag_confirms_it_and_keeps_fts_in_sync() {
        let mut db = open_db();
        insert_item(&db, 1, "portrait");
        let tag_id = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "maid".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert maid");
        let at = 500;
        db.assign_tag(ItemId(1), &ai(tag_id, at, 7_700))
            .expect("ai assigns");

        db.accept_suggested_tag(ItemId(1), tag_id)
            .expect("accept suggestion");

        let assigned = db.list_item_tags(ItemId(1)).expect("list item tags");
        assert_eq!(assigned.len(), 1);
        assert!(!assigned[0].suggested);
        assert_eq!(assigned[0].provenance.source, "user");
        assert_eq!(assigned[0].provenance.confidence_bps, None);
        assert!(assigned[0].provenance.updated_at_ms > at);
        assert_eq!(tags_text(&db, 1), "maid");
        assert!(fts_matches(&db, "maid"));

        // Accepting again is a no-op, not an error, and keeps provenance stable.
        let stable = db.list_item_tags(ItemId(1)).expect("list item tags");
        db.accept_suggested_tag(ItemId(1), tag_id)
            .expect("re-accept");
        let after = db.list_item_tags(ItemId(1)).expect("list item tags");
        assert_eq!(
            after[0].provenance.updated_at_ms,
            stable[0].provenance.updated_at_ms
        );

        // Accepting an absent assignment is a typed NotFound.
        assert!(matches!(
            db.accept_suggested_tag(ItemId(1), TagId(999)),
            Err(PhoenixError::NotFound(_))
        ));
    }

    #[test]
    fn rejecting_suggested_tag_removes_row_and_fts_entry() {
        let mut db = open_db();
        insert_item(&db, 1, "coast");
        let sunset = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "sunset".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert sunset");
        let ocean = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "ocean".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert ocean");
        db.assign_tag(ItemId(1), &ai(sunset, 10, 9_000))
            .expect("ai assigns sunset");
        db.assign_tag(ItemId(1), &ai(ocean, 20, 8_500))
            .expect("ai assigns ocean");
        assert_eq!(tags_text(&db, 1), "ocean sunset");
        assert!(fts_matches(&db, "ocean"));
        assert!(fts_matches(&db, "sunset"));

        db.reject_suggested_tag(ItemId(1), sunset)
            .expect("reject sunset");

        let assigned = db.list_item_tags(ItemId(1)).expect("list item tags");
        assert_eq!(assigned.len(), 1);
        assert_eq!(assigned[0].tag_id, ocean);
        assert_eq!(tags_text(&db, 1), "ocean");
        assert!(fts_matches(&db, "ocean"));
        assert!(!fts_matches(&db, "sunset"));

        // Rejecting again reports the missing assignment.
        assert!(matches!(
            db.reject_suggested_tag(ItemId(1), sunset),
            Err(PhoenixError::NotFound(_))
        ));
    }

    #[test]
    fn assign_tag_errors_are_typed() {
        let mut db = open_db();
        let tag_id = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "ghost".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert ghost");
        assert!(matches!(
            db.assign_tag(ItemId(42), &ai(tag_id, 1, 9_000)),
            Err(PhoenixError::NotFound(_))
        ));

        insert_item(&db, 7, "alive");
        assert!(matches!(
            db.assign_tag(ItemId(7), &ai(TagId(404), 1, 9_000)),
            Err(PhoenixError::NotFound(_))
        ));
    }

    #[test]
    fn sync_item_tags_text_rebuilds_from_assignments() {
        let mut db = open_db();
        insert_item(&db, 1, "garden");
        let rose = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "rose".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert rose");
        let tree = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "tree".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("upsert tree");
        let mut confirmed = user(1_000);
        confirmed.tag_id = rose;
        db.assign_tag(ItemId(1), &confirmed).expect("assign rose");
        db.assign_tag(ItemId(1), &ai(tree, 2_000, 8_100))
            .expect("assign tree");
        assert_eq!(tags_text(&db, 1), "rose tree");

        // Simulate a stale column (e.g. a bulk importer) and repair it.
        db.conn()
            .execute("UPDATE items SET tags_text = 'stale' WHERE id = 1", [])
            .expect("corrupt tags_text");
        assert!(!fts_matches(&db, "rose"));

        db.sync_item_tags_text(ItemId(1)).expect("sync tags_text");
        assert_eq!(tags_text(&db, 1), "rose tree");
        assert!(fts_matches(&db, "rose"));
        assert!(fts_matches(&db, "tree"));

        assert!(matches!(
            db.sync_item_tags_text(ItemId(999)),
            Err(PhoenixError::NotFound(_))
        ));
    }
}
