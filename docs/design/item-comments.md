# Item comments

Comments are notes pinned to a **region** of an image, a **moment** of a video, or the **whole
item**. They are the same comments Eagle keeps in each item's `comments` array, so a library
round-trips through Eagle without losing them.

## Model and storage

- `phoenix_core::comment::ItemComment`: `id` (Eagle-style, 1–64 ASCII letters, digits, `-`, `_`),
  `item_id`, an anchor, `text` (at most 10,000 characters), created / modified times and any
  Eagle keys Suzaku does not know (`eagle_extra_json`, written back unchanged).
- Anchors: `Item`; `Region { x, y, width, height }` in source-image pixels from the top-left
  corner; `Time { seconds }` from the start of the media.
- Table `item_comments` (migration 0018), one row per comment, `UNIQUE(item_id, comment_id)`,
  deleted with its item. Rows keep insertion order, which is Eagle's array order.
- `item_comments_fts` is a trigram FTS5 index over the text, kept current by triggers.
- The migration moves `comments` out of every stored `items.eagle_extra_json` into the table.
  Every later Eagle write (CLI adopt, desktop sync, daemon) does the same in
  `phoenix_db::items::write_item`.

**UNVERIFIED:** Eagle does not document the unit of `x`/`y`/`width`/`height`. Suzaku assumes
source-image pixels and stores the numbers exactly as Eagle wrote them, so an Eagle round trip
is exact whatever the unit.

## Eagle sync

- Each Suzaku change to a comment is stamped on its row (`item_comments.suzaku_edit_ms`). A
  Suzaku delete leaves a tombstone in `item_comment_tombstones`. Either sets bit 64 of
  `items.suzaku_edited` and queues the item in `eagle_dirty`.
- Incoming, the merge is per comment id. A comment Suzaku changed or deleted and has not yet
  synced keeps Suzaku's version (or stays deleted). Every other comment follows Eagle: Eagle's new
  comments are added, its changes taken, and a comment Eagle removed is removed.
- A Suzaku edit beats an Eagle delete. If Eagle removes a comment Suzaku has changed and not yet
  synced, Suzaku keeps it, and Sync to Eagle writes it back into Eagle.
- An Eagle item that drops the `comments` key entirely (rather than writing `[]`) leaves
  Suzaku's comments as they are. Stored Suzaku metadata never carries the key, so "no key" cannot
  mean "deleted".
- Outgoing (Sync to Eagle): for an item with pending comment changes, Suzaku reads Eagle's current
  `comments` array and applies its own changes to it. Deleted ids leave, changed comments replace
  theirs in place, new ones are appended. Comments added in Eagle meanwhile stay. Items without
  pending changes keep Eagle's array untouched; new items get all their comments. Unknown keys on
  each comment are written back.
- Once an item is written, the stamps and tombstones made before the sync read it are cleared,
  and bit 64 too when nothing is left pending.
- An Eagle comment without a usable `id` (missing, or not 1–64 letters, digits, `-`, `_`) gets one
  hashed from the item and the comment's own content: text, anchor, times and other keys. Adding,
  removing or reordering other comments in Eagle does not change it. Identical comments are told
  apart by order, and a generated id never repeats an id already in the array. The import and Sync
  to Eagle work these ids out with the same function. When Sync to Eagle writes the item's
  comments, it writes the ids into Eagle, so a later change to the text in Eagle keeps the id.
- Eagle's text is imported whole even past 10,000 characters. The limit applies only to text a
  Suzaku write changes: moving such a comment, or undoing its deletion, keeps the long text.
- Export (`export`, desktop export) writes each item's comments into its metadata.
- Eagle smart-folder rules on `comments`: "contain" becomes Suzaku's note keyword, which also
  matches item notes and is therefore wider. Every other method is dropped and reported.

## Search

The Notes search scope and the note keyword filter match comment text in the desktop and in
`GET /api/item/list` (`keyword`). From three characters the trigram index is used, below that a
`LIKE` scan.

## Changes and undo

Writes through the HTTP API (a paired phone's assistant included) and the MCP tools are each one
`ChangeOp` in the op log, listed with the other change sets in the desktop Assistant:

- `UpsertComment { comment }`; its inverse is the previous comment, or `DeleteComment`.
- `DeleteComment { item_id, comment_id }`; its inverse is the deleted comment.

They can be undone with `POST /api/changeset/undo` or `suzaku_undo_change_set`.

Suzaku Desktop's own edits go on the desktop Undo stack instead (`Edit::Comment`), not the op log.

Every write, from any of these, marks the comment pending for Sync to Eagle (see above).

## HTTP API (phoenixd)

| Route | Body / query | Answer |
| --- | --- | --- |
| `GET /api/item/comments` | `?id=` (Eagle or numeric id) | `{itemId, comments: [...]}` |
| `POST /api/item/comment/add` | `{itemId, annotation, kind?, x?, y?, width?, height?, duration?}` | `{comment, changeSetId}` |
| `POST /api/item/comment/update` | `{itemId, commentId, annotation?, kind?, ...geometry}` | `{comment, changeSetId}` |
| `POST /api/item/comment/remove` | `{itemId, commentId}` | `{removed, changeSetId}` |

- A comment object is Eagle's (`id`, `annotation`, `lastModified`, plus `x`/`y`/`width`/`height`
  or `duration`) with `kind`, `itemId` and `createdAt` added.
- Without `kind`, four region numbers make a region and `duration` (or `seconds`) a time. A
  partial rectangle, a negative time or both a region and a time is `400`. An unknown item or
  comment is `404`. `update` keeps whatever the body leaves out.
- The writes are mutating routes: they need a bearer token even on loopback. A paired phone may
  call them. Its change sets carry the phone's actor, so it can undo them with
  `POST /api/changeset/undo`.
- `GET /api/item/info` includes the item's `comments` array.

## MCP tools

- `suzaku_list_comments {item_id}` reads.
- `suzaku_add_comment`, `suzaku_update_comment` and `suzaku_remove_comment` write. They take
  `item_id`, `comment_id` (update / remove), `annotation`, `kind`, `x`/`y`/`width`/`height`
  and `seconds`, and answer with a `change_set_id` for `suzaku_undo_change_set`.
- The write tools need Direct Control; the daemon refuses them in Read-Only and Propose Only.

## Suzaku Desktop

- The Info panel has a COMMENTS section for the selected item.
  - Click a comment to select it. A time comment also seeks the open clip there.
  - Click it again to edit its text; × deletes it.
  - The field below adds a comment: on the item, on the region just drawn, or at the pinned time.
- In the viewer, region comments are boxes over the picture; click one to select it.
  - The pin button in the viewer's tool bar, or in the COMMENTS header, starts drawing: drag a
    box, then type the comment. Esc cancels.
  - Regions are shown and drawn only while the picture has no rotate, flip or crop edit, because
    they are stored in the original picture's pixels.
- On the video seek bar every time comment is a pin. A press near a pin seeks exactly to it. The
  clock button in the COMMENTS header pins the next new comment to the current time.
- Every change is one Undo step and marks the item for Sync to Eagle.

## Mobile

`mobile/src/ui/comments.ts` and `PhoenixClient.comments`, `addComment`, `updateComment` and
`removeComment` cover the API. The phone has no comment screens yet (planned).
