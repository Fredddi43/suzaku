//! Library management writes shared by Suzaku Desktop and `phoenixd`: folder create, rename,
//! describe, colour, move and delete, and tag rename and merge. Each function runs inside the caller's connection or
//! transaction and writes only Suzaku's SQLite database; the caller keeps its own caches (the
//! desktop's catalog and folder names, the daemon's index) in step afterwards.

use std::collections::BTreeMap;

use phoenix_core::{
    Folder, FolderId, ItemId, PhoenixError, Result, TagGroup, TagGroupId, TagId, now_ms,
};
use rusqlite::{Connection, OptionalExtension, params};

/// Rows per `WHERE id IN (...)` statement.
const IN_CHUNK: usize = 500;

/// `schema_meta` key of the folder icon colours: a JSON object `{"<folder id>": "#RRGGBB"}`
/// (the `folders` table has no colour column).
pub const FOLDER_COLORS_META_KEY: &str = "folder_colors_json";

fn storage(what: &'static str) -> impl Fn(rusqlite::Error) -> PhoenixError {
    move |e| PhoenixError::Storage(format!("{what}: {e}"))
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

fn folder_exists(conn: &Connection, id: u32) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM folders WHERE id = ?1)",
        [id],
        |row| row.get(0),
    )
    .map_err(storage("look up folder"))
}

fn require_folder(conn: &Connection, id: FolderId) -> Result<()> {
    if folder_exists(conn, id.0)? {
        Ok(())
    } else {
        Err(PhoenixError::NotFound("folder does not exist".into()))
    }
}

/// `#RRGGBB` (the `#` optional, any case) as uppercase `#RRGGBB`; `None` for anything else.
pub fn normalize_hex(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    (hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| format!("#{}", hex.to_ascii_uppercase()))
}

/// Reads the folder colour map inside a statement-capable connection or transaction.
pub fn read_folder_colors(conn: &Connection) -> BTreeMap<String, String> {
    conn.query_row(
        "SELECT value FROM schema_meta WHERE key = ?1",
        [FOLDER_COLORS_META_KEY],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .and_then(|raw| serde_json::from_str(&raw).ok())
    .unwrap_or_default()
}

/// Writes the folder colour map (an empty map removes the key).
pub fn write_folder_colors(
    conn: &Connection,
    colors: &BTreeMap<String, String>,
) -> rusqlite::Result<()> {
    if colors.is_empty() {
        conn.execute(
            "DELETE FROM schema_meta WHERE key = ?1",
            [FOLDER_COLORS_META_KEY],
        )?;
    } else {
        let json = serde_json::to_string(colors).unwrap_or_else(|_| "{}".to_string());
        conn.execute(
            "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![FOLDER_COLORS_META_KEY, json],
        )?;
    }
    Ok(())
}

/// Creates a folder (last among its siblings) inside the caller's transaction.
pub fn create_folder_in_tx(
    conn: &Connection,
    name: &str,
    parent_id: Option<FolderId>,
) -> Result<Folder> {
    let name = name.trim();
    if name.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "folder name must not be empty".into(),
        ));
    }
    let now_ms = now_ms();
    let parent_raw = parent_id.map(|p| i64::from(p.0));
    if let Some(parent) = parent_id
        && !folder_exists(conn, parent.0)?
    {
        return Err(PhoenixError::NotFound(
            "parent folder does not exist".into(),
        ));
    }
    let sort_order: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM folders WHERE parent_id IS ?1",
            [parent_raw],
            |r| r.get(0),
        )
        .map_err(storage("read sibling order"))?;
    conn.execute(
        "INSERT INTO folders (parent_id, name, modified_at_ms, sort_order, pinned)
         VALUES (?1, ?2, ?3, ?4, 0)",
        params![parent_raw, name, now_ms, sort_order],
    )
    .map_err(storage("create folder"))?;
    let id = u32::try_from(conn.last_insert_rowid())
        .map_err(|e| PhoenixError::Storage(format!("folder id: {e}")))?;
    Ok(Folder {
        id: FolderId(id),
        eagle_id: None,
        parent_id,
        name: name.to_string(),
        description: None,
        tags: Vec::new(),
        modified_at_ms: now_ms,
        sort_order: i32::try_from(sort_order).unwrap_or(i32::MAX),
        cover_item_id: None,
        pinned: false,
        item_count: 0,
        unseen_count: 0,
        eagle_extra_json: None,
    })
}

/// Renames a folder.
pub fn rename_folder(conn: &Connection, id: FolderId, new_name: &str) -> Result<()> {
    let new_name = new_name.trim();
    if new_name.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "folder name must not be empty".into(),
        ));
    }
    let changed = conn
        .execute(
            "UPDATE folders SET name = ?1, modified_at_ms = ?2 WHERE id = ?3",
            params![new_name, now_ms(), id.0],
        )
        .map_err(storage("rename folder"))?;
    if changed == 0 {
        return Err(PhoenixError::NotFound("folder does not exist".into()));
    }
    Ok(())
}

/// Sets the description of a folder (blank clears it) and returns what was stored.
pub fn set_folder_description(
    conn: &Connection,
    id: FolderId,
    description: &str,
) -> Result<Option<String>> {
    let trimmed = description.trim();
    let value = (!trimmed.is_empty()).then(|| trimmed.to_string());
    let changed = conn
        .execute(
            "UPDATE folders SET description = ?1, modified_at_ms = ?2 WHERE id = ?3",
            params![value, now_ms(), id.0],
        )
        .map_err(storage("describe folder"))?;
    if changed == 0 {
        return Err(PhoenixError::NotFound("folder does not exist".into()));
    }
    Ok(value)
}

/// Sets (`#RRGGBB`, `#` optional) or clears (`None`) the icon colour of a folder, stored in
/// `schema_meta` under [`FOLDER_COLORS_META_KEY`].
pub fn set_folder_color(conn: &Connection, id: FolderId, color_hex: Option<&str>) -> Result<()> {
    let color = match color_hex {
        Some(raw) => Some(
            normalize_hex(raw)
                .ok_or_else(|| PhoenixError::InvalidInput("color must be #RRGGBB".into()))?,
        ),
        None => None,
    };
    require_folder(conn, id)?;
    let mut colors = read_folder_colors(conn);
    let key = id.0.to_string();
    match color {
        Some(color) => {
            colors.insert(key, color);
        }
        None => {
            colors.remove(&key);
        }
    }
    write_folder_colors(conn, &colors).map_err(storage("write folder colours"))
}

/// Sets or clears (`None`) the custom icon of a folder, stored under the standard Eagle `"icon"`
/// key in `folders.eagle_extra_json` without clobbering any sibling keys (such as `password`,
/// `passwordTips`, `coverId`, or unknown third-party extras). Returns the updated
/// `eagle_extra_json` blob.
pub fn set_folder_icon(
    conn: &Connection,
    id: FolderId,
    icon: Option<&str>,
) -> Result<Option<String>> {
    let existing: Option<Option<String>> = conn
        .query_row(
            "SELECT eagle_extra_json FROM folders WHERE id = ?1",
            [id.0],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage("read folder extra metadata"))?;
    let Some(extra_json) = existing else {
        return Err(PhoenixError::NotFound("folder does not exist".into()));
    };
    let updated = Folder::set_extra_json_icon(extra_json.as_deref(), icon)?;
    conn.execute(
        "UPDATE folders SET eagle_extra_json = ?1, modified_at_ms = ?2 WHERE id = ?3",
        params![updated, now_ms(), id.0],
    )
    .map_err(storage("write folder icon"))?;
    Ok(updated)
}

/// Moves a folder under `new_parent` (`None` = top level) at `sort_order` among its new siblings
/// (`None` = last) and returns that order. Refuses a move into itself or one of its own
/// descendants.
pub fn move_folder_in_tx(
    conn: &Connection,
    id: FolderId,
    new_parent: Option<FolderId>,
    sort_order: Option<i64>,
) -> Result<i64> {
    require_folder(conn, id)?;
    if let Some(parent) = new_parent {
        // Walk up from the target: meeting `id` means the target is inside it.
        let mut cursor = Some(parent.0);
        let mut hops = 0usize;
        while let Some(current) = cursor {
            if current == id.0 {
                return Err(PhoenixError::InvalidInput(
                    "a folder cannot move into itself or its subfolders".into(),
                ));
            }
            let up: Option<Option<u32>> = conn
                .prepare_cached("SELECT parent_id FROM folders WHERE id = ?1")
                .and_then(|mut stmt| stmt.query_row([current], |r| r.get(0)))
                .ok();
            let Some(up) = up else {
                return Err(PhoenixError::NotFound(
                    "target folder does not exist".into(),
                ));
            };
            cursor = up;
            hops += 1;
            if hops > 1_000_000 {
                return Err(PhoenixError::Storage("folder tree is cyclic".into()));
            }
        }
    }
    let parent_raw = new_parent.map(|p| i64::from(p.0));
    let sort_order: i64 = match sort_order {
        Some(order) => order,
        None => conn
            .query_row(
                "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM folders
                 WHERE parent_id IS ?1 AND id != ?2",
                params![parent_raw, id.0],
                |r| r.get(0),
            )
            .map_err(storage("read sibling order"))?,
    };
    conn.execute(
        "UPDATE folders SET parent_id = ?1, sort_order = ?2, modified_at_ms = ?3 WHERE id = ?4",
        params![parent_raw, sort_order, now_ms(), id.0],
    )
    .map_err(storage("move folder"))?;
    Ok(sort_order)
}

/// What happens to the subfolders of a deleted folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FolderDeleteMode {
    /// Subfolders move up to the deleted folder's parent (nothing but the folder disappears).
    Reparent,
    /// The whole subtree is removed. Items are never deleted, only their folder edges.
    Cascade,
}

/// What [`delete_folder_in_tx`] changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderDelete {
    /// Every removed folder (the folder itself first).
    pub removed: Vec<FolderId>,
    /// Surviving subfolders with their new parent and sort order.
    pub reparented: Vec<(FolderId, Option<FolderId>, i32)>,
    /// Subfolders moved up by [`FolderDeleteMode::Reparent`]: `(subfolder, its old parent, its
    /// old sort order)`.
    pub moved_children: Vec<(FolderId, FolderId, i64)>,
    /// `item_folders` edges removed. The items themselves stay in the library.
    pub detached_edges: usize,
    /// Monotonic `modified_at_ms` stamp written to detached items.
    pub stamp: i64,
}

/// Deletes a folder record and its `item_folders` edges inside the caller's transaction. Items
/// are NEVER deleted: they only lose the edge (and show up as Unsorted when it was their last).
/// Subfolders move up to the deleted folder's parent ([`FolderDeleteMode::Reparent`]) or are
/// removed with it ([`FolderDeleteMode::Cascade`]). `before_delete` sees the folders to remove
/// (after any reparenting, before anything is deleted), so the desktop can snapshot them for
/// Undo.
pub fn delete_folder_in_tx(
    conn: &Connection,
    id: FolderId,
    mode: FolderDeleteMode,
    before_delete: impl FnOnce(&Connection, &[u32]) -> Result<()>,
) -> Result<FolderDelete> {
    let parent: Option<Option<u32>> = conn
        .query_row("SELECT parent_id FROM folders WHERE id = ?1", [id.0], |r| {
            r.get(0)
        })
        .ok();
    let Some(parent) = parent else {
        return Err(PhoenixError::NotFound("folder does not exist".into()));
    };

    let mut report = FolderDelete::default();
    let mut removed: Vec<u32> = vec![id.0];
    match mode {
        FolderDeleteMode::Cascade => {
            let mut stmt = conn
                .prepare_cached(
                    "WITH RECURSIVE sub(id) AS (
                         SELECT ?1
                         UNION
                         SELECT f.id FROM folders f JOIN sub s ON f.parent_id = s.id
                     ) SELECT id FROM sub",
                )
                .map_err(storage("read subfolders"))?;
            let sub_ids: Vec<u32> = stmt
                .query_map([id.0], |r| r.get::<_, u32>(0))
                .map_err(storage("read subfolders"))?
                .collect::<rusqlite::Result<_>>()
                .map_err(storage("read subfolders"))?;
            for sid in sub_ids {
                if sid != id.0 {
                    removed.push(sid);
                }
            }
        }
        FolderDeleteMode::Reparent => {
            let kids: Vec<(u32, i64)> = conn
                .prepare_cached(
                    "SELECT id, sort_order FROM folders WHERE parent_id = ?1
                     ORDER BY sort_order ASC, name COLLATE NOCASE ASC, id ASC",
                )
                .and_then(|mut stmt| {
                    stmt.query_map([id.0], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, i64>(1)?)))
                        .map(|rows| rows.flatten().collect())
                })
                .map_err(storage("read subfolders"))?;
            let first_order: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM folders
                     WHERE parent_id IS ?1 AND id != ?2",
                    params![parent, id.0],
                    |r| r.get(0),
                )
                .map_err(storage("read sibling order"))?;
            let now = now_ms();
            let mut reparent_stmt = conn
                .prepare_cached(
                    "UPDATE folders SET parent_id = ?1, sort_order = ?2, modified_at_ms = ?3
                     WHERE id = ?4",
                )
                .map_err(storage("reparent subfolder"))?;
            for (offset, (kid, old_order)) in kids.into_iter().enumerate() {
                report.moved_children.push((FolderId(kid), id, old_order));
                let next_order = first_order + offset as i64;
                reparent_stmt
                    .execute(params![parent, next_order, now, kid])
                    .map_err(storage("reparent subfolder"))?;
                report.reparented.push((
                    FolderId(kid),
                    parent.map(FolderId),
                    i32::try_from(next_order).unwrap_or(i32::MAX),
                ));
            }
        }
    }

    before_delete(conn, &removed)?;
    // Stamp the affected items (they lose a folder) so the daemon's sync delta sees the edit,
    // then delete the edges and the folders explicitly (not relying on cascades).
    let stamp = crate::items::next_item_stamp(conn, now_ms())?;
    report.stamp = stamp;
    for chunk in removed.chunks(IN_CHUNK) {
        let numbered = (0..chunk.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let binds = std::iter::once(stamp).chain(chunk.iter().map(|f| i64::from(*f)));
        conn.execute(
            &format!(
                "UPDATE items SET modified_at_ms = ?1 WHERE id IN
                 (SELECT item_id FROM item_folders WHERE folder_id IN ({numbered}))"
            ),
            rusqlite::params_from_iter(binds),
        )
        .map_err(storage("stamp detached items"))?;
        let ph = placeholders(chunk.len());
        report.detached_edges += conn
            .execute(
                &format!("DELETE FROM item_folders WHERE folder_id IN ({ph})"),
                rusqlite::params_from_iter(chunk.iter()),
            )
            .map_err(storage("detach items"))?;
        conn.execute(
            &format!("DELETE FROM folders WHERE id IN ({ph})"),
            rusqlite::params_from_iter(chunk.iter()),
        )
        .map_err(storage("delete folders"))?;
    }
    // Folder ids are reused (no AUTOINCREMENT): drop the colours of deleted folders so a new
    // folder never inherits one.
    let mut colors = read_folder_colors(conn);
    let before = colors.len();
    for f in &removed {
        colors.remove(&f.to_string());
    }
    if colors.len() != before {
        write_folder_colors(conn, &colors).map_err(storage("write folder colours"))?;
    }
    report.removed = removed.into_iter().map(FolderId).collect();
    Ok(report)
}

// ── Tags ─────────────────────────────────────────────────────────────────────────────────────

fn tag_name(conn: &Connection, id: TagId) -> Result<String> {
    use rusqlite::OptionalExtension;
    conn.prepare_cached("SELECT name FROM tags WHERE id = ?1")
        .and_then(|mut stmt| stmt.query_row([id.0], |r| r.get(0)).optional())
        .map_err(storage("look up tag"))?
        .ok_or_else(|| PhoenixError::NotFound("tag does not exist".into()))
}

/// The items carrying `tag` (confirmed or suggested).
pub fn item_ids_with_tag(conn: &Connection, tag: TagId) -> Result<Vec<ItemId>> {
    let mut stmt = conn
        .prepare_cached("SELECT item_id FROM item_tags WHERE tag_id = ?1")
        .map_err(storage("read tag holders"))?;
    stmt.query_map([tag.0], |r| Ok(ItemId(r.get(0)?)))
        .and_then(|rows| rows.collect())
        .map_err(storage("read tag holders"))
}

/// Another tag already called `name`, compared without case.
pub fn tag_name_taken(conn: &Connection, name: &str, except: TagId) -> Result<Option<TagId>> {
    use rusqlite::OptionalExtension;
    conn.prepare_cached("SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE AND id != ?2")
        .and_then(|mut stmt| {
            stmt.query_row(params![name.trim(), except.0], |r| Ok(TagId(r.get(0)?)))
                .optional()
        })
        .map_err(storage("look up tag name"))
}

/// What [`rename_tag`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagRenamed {
    pub old_name: String,
    /// The items carrying the tag: their `tags_text` and `modified_at_ms` need refreshing.
    pub holders: Vec<ItemId>,
}

/// Renames tag `id`. An empty name is `InvalidInput`; so is a name another tag already uses
/// (compared without case; merge the two instead). A change of case only is allowed. The
/// caller refreshes `tags_text` and the modification time of [`TagRenamed::holders`].
pub fn rename_tag(conn: &Connection, id: TagId, new_name: &str) -> Result<TagRenamed> {
    let new_name = new_name.trim();
    if new_name.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "tag name must not be empty".into(),
        ));
    }
    let old_name = tag_name(conn, id)?;
    if tag_name_taken(conn, new_name, id)?.is_some() {
        return Err(PhoenixError::InvalidInput(format!(
            "a tag named “{new_name}” already exists — use Merge to combine them"
        )));
    }
    conn.execute(
        "UPDATE tags SET name = ?1 WHERE id = ?2",
        params![new_name, id.0],
    )
    .map_err(storage("rename tag"))?;
    Ok(TagRenamed {
        old_name,
        holders: item_ids_with_tag(conn, id)?,
    })
}

/// Returns the parent id of `tag`, or `NotFound` if the tag does not exist.
fn tag_parent_id(conn: &Connection, id: TagId) -> Result<Option<TagId>> {
    use rusqlite::OptionalExtension;
    let raw: Option<Option<u32>> = conn
        .prepare_cached("SELECT parent_id FROM tags WHERE id = ?1")
        .and_then(|mut stmt| stmt.query_row([id.0], |r| r.get(0)).optional())
        .map_err(storage("look up tag parent"))?;
    match raw {
        Some(parent) => Ok(parent.map(TagId)),
        None => Err(PhoenixError::NotFound("tag does not exist".into())),
    }
}

/// Direct child tags of `parent`, ordered by name (case-insensitive) then id.
pub fn direct_child_tag_ids(conn: &Connection, parent: TagId) -> Result<Vec<TagId>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id FROM tags WHERE parent_id = ?1 ORDER BY name COLLATE NOCASE ASC, id ASC",
        )
        .map_err(storage("read child tags"))?;
    stmt.query_map([parent.0], |r| Ok(TagId(r.get(0)?)))
        .and_then(|rows| rows.collect())
        .map_err(storage("read child tags"))
}

/// Creates a new tag with optional `group_id` and optional `parent_id`.
/// Rejects empty names, case-insensitive duplicates, and missing parent tags.
pub fn create_tag(
    conn: &Connection,
    name: &str,
    group_id: Option<TagGroupId>,
    parent_id: Option<TagId>,
) -> Result<phoenix_core::Tag> {
    let name = name.trim();
    if name.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "tag name must not be empty".into(),
        ));
    }
    if tag_name_taken(conn, name, TagId(0))?.is_some() {
        return Err(PhoenixError::InvalidInput(format!(
            "a tag named “{name}” already exists"
        )));
    }
    if let Some(parent) = parent_id {
        tag_name(conn, parent)?;
    }
    conn.execute(
        "INSERT INTO tags (name, group_id, parent_id) VALUES (?1, ?2, ?3)",
        params![name, group_id.map(|g| g.0), parent_id.map(|p| p.0)],
    )
    .map_err(storage("create tag"))?;
    let id = u32::try_from(conn.last_insert_rowid())
        .map_err(|e| PhoenixError::Storage(format!("tag id: {e}")))?;
    Ok(phoenix_core::Tag {
        id: TagId(id),
        name: name.to_string(),
        group_id,
        parent_id,
    })
}

/// Moves tag `id` under `new_parent` (`None` = root level) and returns its previous `parent_id`.
/// Refuses self-parenting and any target that is already a descendant of `id`.
pub fn reparent_tag(
    conn: &Connection,
    id: TagId,
    new_parent: Option<TagId>,
) -> Result<Option<TagId>> {
    let old_parent = tag_parent_id(conn, id)?;
    if let Some(parent) = new_parent {
        // Walk up from the target: meeting `id` means the target is `id` itself or a descendant.
        let mut cursor = Some(parent.0);
        let mut hops = 0usize;
        while let Some(current) = cursor {
            if current == id.0 {
                return Err(PhoenixError::InvalidInput(
                    "a tag cannot be moved under itself or its child tags".into(),
                ));
            }
            let up: Option<Option<u32>> = conn
                .prepare_cached("SELECT parent_id FROM tags WHERE id = ?1")
                .and_then(|mut stmt| stmt.query_row([current], |r| r.get(0)))
                .ok();
            let Some(up) = up else {
                return Err(PhoenixError::NotFound(
                    "target parent tag does not exist".into(),
                ));
            };
            cursor = up;
            hops += 1;
            if hops > 1_000_000 {
                return Err(PhoenixError::Storage("tag hierarchy is cyclic".into()));
            }
        }
    }
    conn.execute(
        "UPDATE tags SET parent_id = ?1 WHERE id = ?2",
        params![new_parent.map(|p| p.0), id.0],
    )
    .map_err(storage("reparent tag"))?;
    Ok(old_parent)
}

/// Alias for [`reparent_tag`] matching spec naming (`set_tag_parent`).
pub fn set_tag_parent(
    conn: &Connection,
    id: TagId,
    new_parent: Option<TagId>,
) -> Result<Option<TagId>> {
    reparent_tag(conn, id, new_parent)
}

/// Promotes all direct children of `tag` to `tag`'s former parent (or `None` if a corrupt cycle
/// makes `former_parent` a descendant of `tag`), returning `(former_parent, promoted_children)`.
fn promote_tag_children_to_former_parent(
    conn: &Connection,
    tag: TagId,
) -> Result<(Option<TagId>, Vec<TagId>)> {
    let former_parent = tag_parent_id(conn, tag)?;
    let children = direct_child_tag_ids(conn, tag)?;
    if children.is_empty() {
        return Ok((former_parent, children));
    }
    // Defensive guard against pre-existing corrupt cycles: never point promoted children at a
    // descendant of `tag` (or at `tag` itself).
    let safe_parent = match former_parent {
        Some(p) if p == tag => None,
        Some(p) => {
            let descendants = crate::tags::list_descendant_tag_ids_in_conn(conn, tag)?;
            if descendants.contains(&p) {
                None
            } else {
                Some(p)
            }
        }
        None => None,
    };
    conn.execute(
        "UPDATE tags SET parent_id = ?1 WHERE parent_id = ?2",
        params![safe_parent.map(|p| p.0), tag.0],
    )
    .map_err(storage("promote child tags"))?;
    Ok((former_parent, children))
}

/// What [`delete_tag`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagDeleted {
    /// Items that carried the deleted tag (their `tags_text` and `modified_at_ms` need refresh).
    pub holders: Vec<ItemId>,
    /// Direct child tags promoted to [`Self::former_parent`].
    pub promoted_children: Vec<TagId>,
    /// The deleted tag's former parent (`None` if it was a root tag).
    pub former_parent: Option<TagId>,
}

/// Deletes tag `id` and its `item_tags` assignments, promoting its direct children to `id`'s
/// former `parent_id` so no subtree is orphaned. Run inside the caller's transaction.
pub fn delete_tag(conn: &Connection, id: TagId) -> Result<TagDeleted> {
    let (former_parent, promoted_children) = promote_tag_children_to_former_parent(conn, id)?;
    let holders = item_ids_with_tag(conn, id)?;
    conn.execute("DELETE FROM item_tags WHERE tag_id = ?1", [id.0])
        .map_err(storage("drop deleted tag assignments"))?;
    conn.execute("DELETE FROM tags WHERE id = ?1", [id.0])
        .map_err(storage("delete tag"))?;
    Ok(TagDeleted {
        holders,
        promoted_children,
        former_parent,
    })
}

/// Folds tag `from` into `into`: every item that carried `from` carries `into` afterwards
/// (deduplicated; a confirmed assignment wins over a suggested one), promotes `from`'s direct
/// children to `from`'s former `parent_id` (cleanly handling merging a tag into its own
/// descendant without creating a cycle or orphaning any subtree), then deletes `from`.
/// Returns the items that carried `from`; the caller refreshes their `tags_text` and
/// modification time. Run it inside the caller's transaction.
pub fn merge_tag_into(conn: &Connection, from: TagId, into: TagId) -> Result<Vec<ItemId>> {
    if from == into {
        return Err(PhoenixError::InvalidInput(
            "cannot merge a tag into itself".into(),
        ));
    }
    tag_name(conn, from)?;
    tag_name(conn, into)?;
    promote_tag_children_to_former_parent(conn, from)?;
    let holders = item_ids_with_tag(conn, from)?;
    conn.execute(
        "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
         SELECT item_id, ?2, suggested, source, updated_at_ms, confidence_bps
         FROM item_tags WHERE tag_id = ?1 AND true
         ON CONFLICT(item_id, tag_id) DO UPDATE SET
             source = CASE WHEN excluded.suggested < item_tags.suggested
                           THEN excluded.source ELSE item_tags.source END,
             confidence_bps = CASE WHEN excluded.suggested < item_tags.suggested
                           THEN excluded.confidence_bps ELSE item_tags.confidence_bps END,
             updated_at_ms = MAX(item_tags.updated_at_ms, excluded.updated_at_ms),
             suggested = MIN(item_tags.suggested, excluded.suggested)",
        params![from.0, into.0],
    )
    .map_err(storage("merge tag assignments"))?;
    conn.execute("DELETE FROM item_tags WHERE tag_id = ?1", [from.0])
        .map_err(storage("drop merged assignments"))?;
    conn.execute("DELETE FROM tags WHERE id = ?1", [from.0])
        .map_err(storage("delete merged tag"))?;
    Ok(holders)
}

// ── Tag groups ───────────────────────────────────────────────────────────────────────────────

/// Default colour assigned to a newly created tag group when none is specified.
pub const DEFAULT_TAG_GROUP_COLOR: &str = "#8E8E93";

fn tag_group_name_taken(conn: &Connection, name: &str, except: Option<TagGroupId>) -> Result<bool> {
    let taken: bool = match except {
        Some(id) => conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tag_groups WHERE name = ?1 COLLATE NOCASE AND id != ?2)",
                params![name, i64::from(id.0)],
                |r| r.get(0),
            )
            .map_err(storage("look up tag group"))?,
        None => conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tag_groups WHERE name = ?1 COLLATE NOCASE)",
                [name],
                |r| r.get(0),
            )
            .map_err(storage("look up tag group"))?,
    };
    Ok(taken)
}

/// Creates a tag group with `name` and optional `#RRGGBB` `color_hex` (defaults to
/// [`DEFAULT_TAG_GROUP_COLOR`]). Rejects empty or case-insensitively duplicate names.
pub fn create_tag_group(
    conn: &Connection,
    name: &str,
    color_hex: Option<&str>,
) -> Result<TagGroup> {
    let name = name.trim();
    if name.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "tag group name must not be empty".into(),
        ));
    }
    let color = match color_hex {
        Some(raw) if !raw.trim().is_empty() => normalize_hex(raw)
            .ok_or_else(|| PhoenixError::InvalidInput("color must be #RRGGBB".into()))?,
        _ => DEFAULT_TAG_GROUP_COLOR.to_string(),
    };
    if tag_group_name_taken(conn, name, None)? {
        return Err(PhoenixError::InvalidInput(format!(
            "a tag group named “{name}” already exists"
        )));
    }
    conn.execute(
        "INSERT INTO tag_groups (name, color_hex, collapsed_by_default) VALUES (?1, ?2, 0)",
        params![name, color],
    )
    .map_err(storage("create tag group"))?;
    let id = u32::try_from(conn.last_insert_rowid())
        .map_err(|e| PhoenixError::Storage(format!("tag group id: {e}")))?;
    Ok(TagGroup {
        id: TagGroupId(id),
        name: name.to_string(),
        color_hex: color,
        collapsed_by_default: false,
    })
}

/// Renames tag group `id` and optionally updates its colour (`#RRGGBB`). Rejects empty names
/// or names already used by another group (case-insensitive).
pub fn rename_tag_group(
    conn: &Connection,
    id: TagGroupId,
    new_name: &str,
    color_hex: Option<&str>,
) -> Result<TagGroup> {
    let new_name = new_name.trim();
    if new_name.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "tag group name must not be empty".into(),
        ));
    }
    let existing: Option<(String, bool)> = conn
        .query_row(
            "SELECT color_hex, collapsed_by_default FROM tag_groups WHERE id = ?1",
            [i64::from(id.0)],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0)),
        )
        .optional()
        .map_err(storage("look up tag group"))?;
    let Some((current_color, collapsed_by_default)) = existing else {
        return Err(PhoenixError::NotFound("tag group does not exist".into()));
    };
    let next_color = match color_hex {
        Some(raw) if !raw.trim().is_empty() => normalize_hex(raw)
            .ok_or_else(|| PhoenixError::InvalidInput("color must be #RRGGBB".into()))?,
        _ => current_color,
    };
    if tag_group_name_taken(conn, new_name, Some(id))? {
        return Err(PhoenixError::InvalidInput(format!(
            "a tag group named “{new_name}” already exists"
        )));
    }
    conn.execute(
        "UPDATE tag_groups SET name = ?1, color_hex = ?2 WHERE id = ?3",
        params![new_name, next_color, i64::from(id.0)],
    )
    .map_err(storage("rename tag group"))?;
    Ok(TagGroup {
        id,
        name: new_name.to_string(),
        color_hex: next_color,
        collapsed_by_default,
    })
}

/// Deletes tag group `id`, cleanly ungrouping all of its tags (`tags.group_id = NULL`) without
/// deleting any tags or items. Returns `(deleted_group_name, ungrouped_tag_count)`.
pub fn delete_tag_group(conn: &Connection, id: TagGroupId) -> Result<(String, usize)> {
    let name: Option<String> = conn
        .query_row(
            "SELECT name FROM tag_groups WHERE id = ?1",
            [i64::from(id.0)],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage("look up tag group"))?;
    let Some(name) = name else {
        return Err(PhoenixError::NotFound("tag group does not exist".into()));
    };
    let ungrouped = conn
        .execute(
            "UPDATE tags SET group_id = NULL WHERE group_id = ?1",
            [i64::from(id.0)],
        )
        .map_err(storage("ungroup tags"))?;
    conn.execute("DELETE FROM tag_groups WHERE id = ?1", [i64::from(id.0)])
        .map_err(storage("delete tag group"))?;
    Ok((name, ungrouped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhoenixDb;
    use crate::tags::TagRepository;
    use phoenix_core::Tag;

    #[test]
    fn tag_group_create_rename_and_delete_preserves_tags() {
        let mut db = PhoenixDb::open_in_memory().expect("open db");
        let created = create_tag_group(db.conn(), "Style", Some("#3e63dd")).expect("create");
        assert_eq!(created.name, "Style");
        assert_eq!(created.color_hex, "#3E63DD");

        // Duplicate name (case-insensitive) is rejected.
        assert!(create_tag_group(db.conn(), "style", None).is_err());
        assert!(create_tag_group(db.conn(), "   ", None).is_err());

        // Assign a tag to the group.
        let tag_id = db
            .upsert_tag(&Tag {
                id: TagId(0),
                name: "watercolor".into(),
                group_id: Some(created.id),
                parent_id: None,
            })
            .expect("tag");

        // Rename group and update color.
        let renamed =
            rename_tag_group(db.conn(), created.id, "Medium", Some("#30a46c")).expect("rename");
        assert_eq!(renamed.name, "Medium");
        assert_eq!(renamed.color_hex, "#30A46C");

        // Case-only rename is allowed.
        let recased = rename_tag_group(db.conn(), created.id, "medium", None).expect("recase");
        assert_eq!(recased.name, "medium");
        assert_eq!(recased.color_hex, "#30A46C");

        // Delete group: ungroups its tags without deleting them.
        let (deleted_name, ungrouped) = delete_tag_group(db.conn(), created.id).expect("delete");
        assert_eq!(deleted_name, "medium");
        assert_eq!(ungrouped, 1);

        let tags = db.list_tags().expect("tags");
        let tag = tags.into_iter().find(|t| t.id == tag_id).expect("tag kept");
        assert_eq!(tag.name, "watercolor");
        assert_eq!(tag.group_id, None);
        assert!(db.list_tag_groups().expect("groups").is_empty());
    }

    #[test]
    fn set_folder_icon_persists_in_eagle_extra_json_and_preserves_siblings() {
        use crate::folders::FolderRepository;

        let db = PhoenixDb::open_in_memory().expect("open db");
        let folder = create_folder_in_tx(db.conn(), "Design", None).expect("create folder");
        db.conn()
            .execute(
                "UPDATE folders SET eagle_extra_json = ?1 WHERE id = ?2",
                params![
                    r#"{"password":"vault-hash","passwordTips":"hint","coverId":"ITM123","customKey":42}"#,
                    folder.id.0
                ],
            )
            .expect("seed extra");

        let updated = set_folder_icon(db.conn(), folder.id, Some("palette")).expect("set icon");
        let parsed: serde_json::Value =
            serde_json::from_str(updated.as_deref().expect("json")).expect("valid json");
        assert_eq!(parsed["icon"], "palette");
        assert_eq!(parsed["password"], "vault-hash");
        assert_eq!(parsed["passwordTips"], "hint");
        assert_eq!(parsed["coverId"], "ITM123");
        assert_eq!(parsed["customKey"], 42);

        let loaded = db
            .get_folder(folder.id)
            .expect("get folder")
            .expect("folder exists");
        assert_eq!(loaded.icon().as_deref(), Some("palette"));
        assert_eq!(loaded.password_verifier().as_deref(), Some("vault-hash"));

        // Reset icon back to default while keeping every other key intact.
        let cleared = set_folder_icon(db.conn(), folder.id, None).expect("clear icon");
        let parsed: serde_json::Value =
            serde_json::from_str(cleared.as_deref().expect("json")).expect("valid json");
        assert!(parsed.get("icon").is_none());
        assert_eq!(parsed["password"], "vault-hash");
        assert_eq!(parsed["customKey"], 42);

        // Missing folder and invalid icon identifier both error cleanly.
        assert!(set_folder_icon(db.conn(), FolderId(9999), Some("star")).is_err());
        assert!(set_folder_icon(db.conn(), folder.id, Some("bad\nicon")).is_err());
    }

    #[test]
    fn tag_hierarchy_descendants_reparent_cycle_checks_delete_and_merge() {
        use crate::tags::{list_descendant_tag_ids, list_descendant_tag_ids_for_roots};
        use phoenix_core::Provenance;

        let mut db = PhoenixDb::open_in_memory().expect("open db");
        // Build a 4-level tree: lighting -> studio -> rim -> hair_rim, plus lighting -> natural
        let lighting = create_tag(db.conn(), "lighting", None, None).expect("lighting");
        let studio = create_tag(db.conn(), "studio", None, Some(lighting.id)).expect("studio");
        let rim = create_tag(db.conn(), "rim", None, Some(studio.id)).expect("rim");
        let hair_rim = create_tag(db.conn(), "hair_rim", None, Some(rim.id)).expect("hair_rim");
        let natural = create_tag(db.conn(), "natural", None, Some(lighting.id)).expect("natural");

        // Duplicate name (case-insensitive) is rejected even under another parent.
        assert!(matches!(
            create_tag(db.conn(), "RIM", None, Some(natural.id)),
            Err(PhoenixError::InvalidInput(_))
        ));

        // Recursive descendant lookup covers deep trees.
        assert_eq!(
            list_descendant_tag_ids(&db, lighting.id).expect("descendants"),
            vec![lighting.id, studio.id, rim.id, hair_rim.id, natural.id]
        );
        assert_eq!(
            list_descendant_tag_ids(&db, studio.id).expect("studio descendants"),
            vec![studio.id, rim.id, hair_rim.id]
        );
        assert_eq!(
            list_descendant_tag_ids_for_roots(
                db.conn(),
                &[i64::from(rim.id.0), i64::from(natural.id.0)]
            )
            .expect("multi-root"),
            vec![
                i64::from(rim.id.0),
                i64::from(hair_rim.id.0),
                i64::from(natural.id.0),
            ]
        );

        // Self-parenting and descendant-parenting are rejected.
        assert!(matches!(
            reparent_tag(db.conn(), lighting.id, Some(lighting.id)),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            reparent_tag(db.conn(), lighting.id, Some(hair_rim.id)),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            reparent_tag(db.conn(), studio.id, Some(rim.id)),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            reparent_tag(db.conn(), studio.id, Some(TagId(9999))),
            Err(PhoenixError::NotFound(_))
        ));

        // Valid reparenting: move `rim` (with `hair_rim`) under `natural`, then back to root.
        let prev = reparent_tag(db.conn(), rim.id, Some(natural.id)).expect("move rim");
        assert_eq!(prev, Some(studio.id));
        assert_eq!(
            list_descendant_tag_ids(&db, natural.id).expect("natural desc"),
            vec![rim.id, hair_rim.id, natural.id]
        );
        assert_eq!(
            list_descendant_tag_ids(&db, studio.id).expect("studio desc"),
            vec![studio.id]
        );

        // Flat upsert_tag (e.g. Eagle re-adoption updating group_id) preserves parent_id.
        let group = create_tag_group(db.conn(), "Lighting", Some("#14b8a6")).expect("group");
        db.upsert_tag(&Tag {
            id: rim.id,
            name: "rim".into(),
            group_id: Some(group.id),
            parent_id: None,
        })
        .expect("upsert group");
        let listed = db.list_tags().expect("list tags");
        let rim_row = listed.iter().find(|t| t.id == rim.id).expect("rim row");
        assert_eq!(rim_row.group_id, Some(group.id));
        assert_eq!(rim_row.parent_id, Some(natural.id));

        // Deleting a parent (`natural`, child of `lighting`) promotes its direct child (`rim`)
        // to `lighting` so the `rim -> hair_rim` subtree is never orphaned.
        let deleted = delete_tag(db.conn(), natural.id).expect("delete natural");
        assert_eq!(deleted.former_parent, Some(lighting.id));
        assert_eq!(deleted.promoted_children, vec![rim.id]);
        let listed = db.list_tags().expect("list after delete");
        let rim_after = listed.iter().find(|t| t.id == rim.id).expect("rim kept");
        assert_eq!(rim_after.parent_id, Some(lighting.id));
        let hair_after = listed
            .iter()
            .find(|t| t.id == hair_rim.id)
            .expect("hair_rim kept");
        assert_eq!(hair_after.parent_id, Some(rim.id));

        // Merging a parent (`lighting`) into its own descendant (`hair_rim`) promotes `lighting`'s
        // direct children (`studio`, `rim`) to root (`None`), moves item assignments to `hair_rim`,
        // and leaves an acyclic forest with zero orphans!
        db.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                 VALUES (1, 'E1', 'shot', 'png', 'image', 1, 1)",
                [],
            )
            .expect("insert item");
        db.assign_tag(
            ItemId(1),
            &phoenix_core::TagAssignment {
                tag_id: lighting.id,
                suggested: false,
                provenance: Provenance {
                    source: "user".into(),
                    updated_at_ms: 1,
                    confidence_bps: None,
                },
            },
        )
        .expect("assign lighting");
        let holders = merge_tag_into(db.conn(), lighting.id, hair_rim.id)
            .expect("merge parent into descendant");
        assert_eq!(holders, vec![ItemId(1)]);
        let after_merge = db.list_tags().expect("tags after merge");
        assert!(after_merge.iter().all(|t| t.id != lighting.id));
        assert_eq!(
            after_merge
                .iter()
                .find(|t| t.id == rim.id)
                .unwrap()
                .parent_id,
            None
        );
        assert_eq!(
            after_merge
                .iter()
                .find(|t| t.id == studio.id)
                .unwrap()
                .parent_id,
            None
        );
        assert_eq!(
            after_merge
                .iter()
                .find(|t| t.id == hair_rim.id)
                .unwrap()
                .parent_id,
            Some(rim.id)
        );
        // Descendant lookup on `rim` still terminates cleanly and finds `[rim, hair_rim]`.
        assert_eq!(
            list_descendant_tag_ids(&db, rim.id).expect("rim desc"),
            vec![rim.id, hair_rim.id]
        );

        // Even a manually corrupted DB cycle terminates cleanly in `list_descendant_tag_ids`.
        db.conn()
            .execute(
                "UPDATE tags SET parent_id = ?1 WHERE id = ?2",
                params![hair_rim.id.0, rim.id.0],
            )
            .expect("inject cycle");
        assert_eq!(
            list_descendant_tag_ids(&db, rim.id).expect("cyclic desc terminates"),
            vec![rim.id, hair_rim.id]
        );
    }
}
