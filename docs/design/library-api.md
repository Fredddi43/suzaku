# Library management API

`phoenixd` routes and MCP tools that manage the library itself: the trash, media refresh,
folders, tags and tag groups, Smart Folders, and the library history.
Where Eagle's web API has the same action, the route takes Eagle's path and body, so Eagle
scripts and plugins can call it unchanged (with the bearer token every mutating route needs).
Every route here needs the bearer token, even on loopback, and answers in the JSend envelope.
The read-only `GET` routes (`folder/listRecent`, `tag/groups`, `smartFolder/list`,
`library/history`) are the
exceptions to the rules below: they write nothing, so Read-Only Mode does not apply.

## Rules shared by every route

- **Read-Only Mode.** While Suzaku Desktop's Read-Only Mode is on (`read_only_mode: true` in
  the `desktop_settings.json` the daemon also reads the MCP policy from), every route and MCP
  tool here answers `423` (MCP: `read_only`) and writes nothing. The file is read on every call.
  Without a settings file (a headless daemon) the routes are writable. Every other route that
  changes the library answers `423` too, for a paired phone as well: item and batch updates,
  image edits, uploads and captures, tags, comments, scripts, and applying or undoing a change
  set (also over RPC). `library/info` reports the state as `readOnlyMode`.
- **MCP.** Each route has an MCP tool on the same code. Every one needs Direct Control in
  Settings → MCP & Sync; Read Only and Propose Only refuse them with `forbidden`.
- **Eagle files.** Nothing here writes into an adopted Eagle library.

## Trash

| Route | Body | Reply `data` |
| --- | --- | --- |
| `POST /api/item/moveToTrash` (Eagle) | `itemIds` (or `ids`): 1 to 10,000 item ids | `changeSetId`, `trashed`, `alreadyTrashed` |
| `POST /api/item/restoreFromTrash` | the same | `changeSetId`, `restored`, `notInTrash` |
| `POST /api/item/deletePermanently` | the same | `deleted`, `deletedIds`, `notDeleted`, `uploadDirsRemoved`, `undoable: false` |
| `POST /api/item/emptyTrash` | none | `deleted`, `keptInEagleTrash`, `uploadDirsRemoved`, `undoable: false` |

- Ids are Eagle ids or numeric ids, as strings or numbers. An unknown id fails the whole call
  with `404` before anything is written.
- Moving to and restoring from the trash is one change set through the op log, so
  `POST /api/changeset/undo` with the returned `changeSetId` reverts it, and a restore's undo
  puts back the original trash time. Items already where they should be are listed and left
  out of the change set, so its undo never touches them; when none is left, `changeSetId` is
  `null`. A paired phone may trash and restore, and undo what it did. The change set is recorded
  as the phone's (actor `mobile-assistant`) or, with the local token, as `api`.
- Permanent deletion is never a default and has its own routes. It needs the local per-run
  token (a paired phone gets `403`) and is not undoable. `deletePermanently` only takes items
  that are already in the trash: one that is not fails the call with `409` and nothing is
  deleted. Both routes delete through the same function as the desktop's Empty Trash, so items
  still in Eagle's own trash are kept (`notDeleted`, `keptInEagleTrash`): they are Eagle's to
  empty. Suzaku's own copies under `<data_dir>/uploads/<id>.info` are removed afterwards, with
  the same guard as the 30-day trash purge. Phones see the deletion as a tombstone in
  `/api/sync/delta` (`deletedIds`).
- MCP: `suzaku_move_to_trash` and `suzaku_restore_from_trash` (`item_ids`; undo with
  `suzaku_undo_change_set` and the returned `change_set_id`), `suzaku_delete_permanently`
  (`item_ids`) and `suzaku_empty_trash` (`confirm: true` is required).

## Media refresh

`POST /api/item/refreshPalette` and `POST /api/item/refreshThumbnail` take Eagle's `{id}`. Both
decode the item's original again with the probe an upload runs and store the new colour
palette, upright size and perceptual hash. The reply carries `palettes`, `width`, `height` and
`thumbnailRewritten`.

`refreshThumbnail` also replaces the `{name}_thumbnail.*` file, but only for an item whose files
Suzaku owns (`<data_dir>/uploads/<id>.info`). The thumbnail of an item in an adopted Eagle
library is Eagle's file and is left alone (`thumbnailRewritten: false`); the palette is still
refreshed. An original that cannot be decoded as an image or a video answers `422`.

`POST /api/item/setThumbnail` takes `{id}` plus either `dataBase64` (base64-encoded image bytes,
with optional `data:image/...;base64,` prefix) or `path` (local image file path, up to 32 MiB;
larger payloads answer `413`). It sets a custom thumbnail for any item (including non-previewable
files and adopted Eagle items) by writing a bounded 512 px `{name}_thumbnail.{jpg,webp}` sidecar
(falling back to `{id}_thumbnail.{jpg,webp}` when `name` is unsafe or ends with `_thumbnail`, or
`{id}_custom_thumbnail.{jpg,webp}` if that would collide with the original file, and never
deleting the resolved original file) into Suzaku's own `<data_dir>/uploads/<id>.info/` directory
via the shared `phoenix_media::custom_thumb` pipeline — never touching an adopted Eagle library —
and updating the item's colour palette, perceptual hash, and `modified_at_ms` so desktop and
mobile clients refresh cleanly. It requires the local per-run token (a paired phone gets `403`),
obeys Read-Only Mode (`423`), and enforces locked-folder access. An unreadable image answers `422`.

`POST /api/item/resetThumbnail` takes `{id}` and removes any custom thumbnail or video-cover
override under `<data_dir>/uploads/<id>.info/` (never touching an adopted Eagle library or any
original file, even an original named `*_thumbnail.*`, and pruning `<id>.info/` when it becomes
empty). For Suzaku-owned images and videos, it regenerates the default 512 px thumbnail or video
poster frame from the original via the standard refresh pipeline (answering `422` if a
Suzaku-owned image or video's default thumbnail/cover cannot be regenerated, without removing the
existing thumbnail);
for adopted Eagle items, removing the override restores Eagle's original thumbnail/poster and
re-probes the original (or Eagle's sidecar when probing the original is unavailable) to restore
the colour palette and perceptual hash (clearing both for non-previewable items and clearing
`phash` for videos). It bumps `modified_at_ms` and returns `id`, `palettes`, `width`, `height`,
`customThumbnailRemoved`, `thumbnailRegenerated`, `thumbnailPath` (or `null`), and
`modifiedAtMs`. It requires a bearer token (desktop primary or paired mobile; browser extension
origins get `403`), obeys Read-Only Mode (`423`), and enforces locked-folder access (returning a
uniform `404` when locked so locked item IDs are indistinguishable from absent IDs).

Photoshop `.psd` items are classified as `kind: "image"` with MIME type
`image/vnd.adobe.photoshop` on `/api/item/original` and true PSD header dimensions stored on
ingest/refresh. Font items (`.ttf`, `.otf`, `.woff`, `.woff2`, `.ttc`) remain `kind: "other"` with
their corresponding `font/*` MIME types on `/api/item/original` and generate specimen thumbnails on
ingest/refresh without populating image dimensions or perceptual hashes. When no sidecar thumbnail
exists yet, `GET /api/item/thumbnail` renders a bounded on-demand preview (lossless WebP for
SVG/SVGZ, transparent PSDs, and font specimens via `RenderFont`; compact JPEG for opaque PSDs) with
single-flight request coalescing, a unified bounded in-memory LRU cache (`svg_thumb_cache`,
`psd_thumb_cache`, `font_thumb_cache`) plus an atomic, size-capped `<data_dir>/render_cache/` disk
cache (for non-protected items), and per-renderer semaphores (`svg_render`, `psd_render`,
`font_render`, answering `503` with `Retry-After` if saturated); mobile clients always render `.psd`
and font items via `/api/item/thumbnail`. Password-protected SVG, PSD, font, and PDF renders bypass
shared memory and disk caches completely and respond with `Cache-Control: no-store`.

MCP: `suzaku_refresh_item` (`item_id`, optional `thumbnail`).

### Video scrub preview & frame capture

- **`GET /api/item/scrubPreview?id=<id>&atMs=<ms>`:** Extracts a compact JPEG preview frame
  (max 320 px edge, capped at 4 MiB) for timeline scrubbing using `ffmpeg` with explicit argv (no
  shell), bounded concurrency (2 permits; answers `503` with `Retry-After` if saturated), and
  request-drop cancellation. Requires a bearer token (desktop primary or paired mobile; browser
  extension origins are rejected with `403`) and enforces locked-folder access (returning uniform
  `404` when locked so locked item IDs are indistinguishable from absent IDs).
  `atMs` is quantized to 1-second buckets clamped to `[0, durationMs]`. Non-protected previews are
  cached strictly in memory (`ScrubPreviewCache`, 32 MiB / 512 entries) and returned with
  `Cache-Control: private, max-age=3600`, `ETag`, and `304 Not Modified` support; password-protected
  items bypass the shared cache completely, re-verify folder unlock before returning bytes, and send
  `Cache-Control: no-store`.
- **`POST /api/item/captureFrame`:** Accepts `{ id, positionMs, mode: "thumbnail" | "newItem" }`.
  Requires a bearer token (desktop or paired mobile; browser extensions get `403`), obeys Read-Only
  Mode (`423`), and enforces locked-folder access (returning uniform `404` when locked). Extracts a full-resolution PNG frame
  (capped at 32 MiB, bounded concurrency and request-drop cancellation):
  - `mode: "thumbnail"` applies the frame through the custom thumbnail pipeline into Suzaku's own
    `<data_dir>/uploads/<id>.info/` directory (never modifying adopted Eagle libraries or overwriting
    `*_thumbnail.*` originals), updating palettes, pHash, and a monotonic `modified_at_ms` stamp.
  - `mode: "newItem"` writes `<video_name>_<mm-ss>.png` (sanitized via `sanitize_filename` and
    length-bounded) plus its thumbnail into `<data_dir>/uploads/<new_id>.info/`, inheriting the
    source video's folders, tags, URL, and `content_rating`, and returns the new item metadata.

## Folders

| Route | Body | Notes |
| --- | --- | --- |
| `POST /api/folder/create` (Eagle) | `folderName`, optional `parent`, `description`, `color` | New folders sort last among their siblings. |
| `POST /api/folder/rename` (Eagle) | `folderId`, `newName` | |
| `POST /api/folder/update` (Eagle) | `folderId` and any of `newName`, `newDescription`, `newColor`, `parent`, `index` | `parent: null` moves to the top level. |
| `POST /api/folder/move` | `folderId`, `parent` (`null` = top level), optional `index` | `index` is the position among the new siblings (default last). |
| `POST /api/folder/delete` | `folderId`, optional `mode` | `reparent` (default) moves the subfolders up; `cascade` removes the subtree. Items are never deleted, only filed out. |
| `GET /api/folder/listRecent` (Eagle) | — | The 20 folders changed most recently (created, renamed, described or moved). Suzaku keeps no separate "recently used" list. |

- A folder is named by its Eagle id, its numeric id or a unique name. The writes answer the folder in the shape of Eagle's folder routes (`id`, `name`, `description`, `children`, `modificationTime`, `images`, `folders`, `imagesMappings`, `tags`, `isExpand`), plus `numericId`, `parent`, `itemCount`, `color` (`#RRGGBB`) and `iconColor` (the nearest Eagle colour name). `delete` answers `removed`, `itemsFiledOut`, `subfoldersMovedUp` and `undoable: false`.
- Colours take Eagle's names (`red`, `orange`, `yellow`, `green`, `aqua`, `blue`, `purple`, `pink`) or `#RRGGBB`. `none`, an empty string or `null` clears the colour.
- The writes are the desktop's own folder operations (`phoenix_db::manage`), in one transaction per call. They are not op-log change sets, so the API has no undo for them. The desktop's own Undo history covers only edits made in the desktop.
- Every folder write needs the local per-run token (a paired phone gets `403`: it files items through `item/update`, it does not reshape the folder tree), with one narrow exception: requests with a browser extension `Origin` may also call `POST /api/folder/create` (running untrusted with `session_id = 0`, so locked parent folders remain inaccessible with `403` and Read-Only Mode still returns `423`).
- MCP: `suzaku_create_folder` (`name`, `parent`, `description`, `color`), `suzaku_update_folder` (`folder_id` and any of `name`, `description`, `color`, `parent`, `index`) and `suzaku_delete_folder` (`folder_id`, `mode`).

## Tags and tag groups

| Route | Body | Notes |
| --- | --- | --- |
| `POST /api/tag/rename` | `name`, `newName`; or Eagle's `tags: [{oldName, newName}]` | A name another tag has (compared without case) is `409`: merge them. A change of case is a rename. |
| `POST /api/tag/merge` | `source`, `target`; or Eagle's `operations: [{source, target}]` | Every item with `source` gets `target` (a confirmed assignment wins over a suggestion), then `source` is deleted. A `target` no tag has yet renames `source` (`renamed: true`). |
| `POST /api/tag/parent` | `id` (or `name`) and `parentId` (`null` for root); or `tags: [{id \| name, parentId}]` | Sets or clears a tag's parent in the v26 tag hierarchy (see [tag-write-path.md](tag-write-path.md)). Rejects self-parenting and cycles with `400`, missing tags/parents with `404`. `GET /api/tag/list` and `POST /api/tag` also expose `parentId`; deleting a parent promotes its direct children. |
| `GET /api/tag/groups` | — | Every group: `id`, `name`, `color`, `tags` (names). Any paired caller. |
| `POST /api/tag/group/create` | `name`, optional `color`, `tags` | A name in use (compared without case) is `409`. Without `color` the group is grey. |
| `POST /api/tag/group/update` | `groupId` (or `name`) and any of `newName`, `color`, `addTags`, `removeTags` | `addTags` moves tags in from any group; `removeTags` ungroups tags of this group. |
| `POST /api/tag/group/delete` | `groupId` (or `name`) | Its tags stay, ungrouped (`ungroupedTags`). |

- A tag is named by its exact name, else the one tag with that name in another case, else its
  numeric id. A group is named by its name (any case) or id. Colours are Eagle's names or
  `#RRGGBB`, as for folders.
- Each call is one transaction: one unknown tag or clash in a batch and nothing changes.
- Rename and merge are the desktop's own tag operations (`phoenix_db::manage`). They refresh
  `tags_text` and the modification time of every item that carries the tag, so phones pick
  the change up through `/api/sync/delta` and the Eagle sync-back sees the items as changed.
  Group changes touch no item; clients read the groups again from `/api/library/info` or
  `GET /api/tag/groups`.
- None of these is in the op log, so the API has no undo for them (`undoable: false`).
- Rename, merge, and tag-group writes need the local per-run token; a paired phone gets `403`.
  `POST /api/tag/parent` is also allowed for authenticated paired phones (affecting only tags
  visible to the caller's session) while Read-Only Mode is off. Creating, regrouping and
  deleting single tags stays with `POST /api/tag`, `/api/tag/group` and `/api/tag/delete`
  (see `docs/design/tag-write-path.md`); those routes obey Read-Only Mode too.
- MCP: `suzaku_rename_tag` (`tag`, `new_name`), `suzaku_merge_tags` (`source`, `target`),
  `suzaku_set_tag_parent` (`tag`, `parent`), `suzaku_create_tag_group` (`name`, `color`, `tags`),
  `suzaku_update_tag_group` (`group` and any of `name`, `color`, `add_tags`, `remove_tags`) and
  `suzaku_delete_tag_group` (`group`).

## Smart Folders

| Route | Body | Reply `data` |
| --- | --- | --- |
| `GET /api/smartFolder/list` | — | The presets as Suzaku stores them (any paired caller). |
| `POST /api/smartFolder/create` | `name` and either `conditions` (Eagle) or native Suzaku preset fields (`preset`, `smartFolder`, `query`, or top-level preset fields) | `smartFolder` (the stored preset, id `api-…`), `droppedRules` |
| `POST /api/smartFolder/update` | `id` and `name`, `conditions`, and/or native preset fields | the same |
| `POST /api/smartFolder/delete` | `id` | `deleted` (the preset), `undoable: false` |

- Rules may come either as Eagle's `conditions` or as a native Suzaku preset payload:
  - **Eagle `conditions`:** rule groups `{match: "AND"|"OR", boolean?, rules: [{property, method, value, unit?}]}`. They are translated by the same code as the Eagle Smart Folder import, so the same rules carry over: one Suzaku cannot express is dropped and listed in `droppedRules`, and the preset then shows a superset of what Eagle would. When no rule translates, the call is `400`. A `folders` rule names folders by Eagle id or numeric id.
  - **Native Suzaku presets:** the `SmartFolderPreset` JSON shape returned by `GET /api/smartFolder/list` (passed at top level or under `preset` / `smartFolder`, including `kinds` values `image`, `animated_image`, `video`, `other`, and the `"font"` / `"fonts"` shorthand which normalizes into `extensions: ["ttf", "otf", "woff", "woff2", "ttc"]` with `kinds: []`, intersecting any supplied font extensions and rejecting mixed media kinds like `["image", "font"]` or conflicting non-font extensions with `400`; `extra.custom_color: {r, g, b, tolerance}` with `0..=255` channels and `tolerance <= 100`; `extra.exif: {camera_text?, lens_text?, iso?, aperture?, focal_length_mm?, exposure_secs?, has_gps?, gps_bbox?}` with positive finite bounded spans — `iso > 0`, `aperture > 0`, `focal_length_mm > 0`, `exposure_secs > 0` — and `min <= max`, boolean `has_gps`, and `gps_bbox: {min_lat, min_lon, max_lat, max_lon}` with finite WGS-84 bounds (`min_lat <= max_lat`, `min_lon <= max_lon`); and `extra.folders` as numeric or Eagle folder ids) or a mobile `CollectionQuery` under `query` (which must include `base`). Native payloads validate strictly (`400` on unknown keys, invalid fields, or unknown folders) and round-trip without Eagle-condition translation (`droppedRules: []`). Passing both `conditions` and native preset fields is `400`.
- **Limits:** Smart Folder write bodies are capped at 64 KiB (`413` above); `name` is at most 200 characters; `search_query`, `extra.url_text`, `extra.note_text`, `extra.exif.camera_text`, and `extra.exif.lens_text` are at most 1,024 characters; list fields (`tags`, `excluded_tags`, `extensions`, `oklab_bins`, `extra.folders`) hold at most 256 entries; and a library holds at most 200 Smart Folders (`400` on create when full).
- The presets are one list in the library database, the one Suzaku Desktop saves. While none
  was ever saved the list is the desktop's three built-ins, and the first write keeps them.
- `id` takes a preset id or a unique name (any case). Updating with `{id, name}` (or `{id, preset: {name}}` with no rule fields) renames in place and preserves all existing rules and `extra` fields. Passing `conditions`, `query`, or any native rule field replaces the preset's rules wholesale (honoring `name` at top level or inside `preset`/`smartFolder`, or keeping the current name when omitted).
- Suzaku Desktop shows API changes after it reloads the list (opening the library). When it
  saves its own Smart Folder edits first, it keeps presets the API added, and an API update or
  delete wins over a preset the desktop has not changed itself; for one it changed, the
  desktop's version wins.
- The daemon does not evaluate presets, so there is no "items of this Smart Folder" route:
  open it in the desktop or the phone, which evaluate the rules themselves.
- Any authenticated caller (the local per-run token or a paired mobile device) may create,
  update and delete Smart Folders while Read-Only Mode is off; Read-Only Mode refuses all
  writes with `423`. MCP tools (`suzaku_create_smart_folder`, `suzaku_update_smart_folder`,
  `suzaku_delete_smart_folder`) still require Direct Control.

## Item info camera EXIF

`GET /api/item/info?id=<id>` includes an optional `exif` object when extracted camera EXIF metadata is present in `item_exif` (verifying `(file_mtime_ns, file_size)` against the stored original on disk when present, or falling back to a bounded disk probe when missing/stale): `make`, `model`, `camera`, `lensModel`, `iso`, `aperture`, `apertureLabel`, `focalLengthMm`, `focalLength35mm`, `focalLengthLabel`, `exposureSecs`, `exposureLabel`, `takenAt`, `gpsLatitude`, `gpsLongitude`, and `gpsAltitudeM` (empty fields are omitted, and `exif` is omitted when the item has no camera or GPS EXIF). Locked-folder checks execute before reading `item_exif` or touching disk and return a uniform `404` (as do `GET /api/item/comments` and media routes such as `/api/item/original`, `/api/item/thumbnail`, `/api/item/scrubPreview`, and `/api/item/pdf-page`) so locked items do not act as a 403-vs-404 existence oracle.

## Browser extension capture access

`phoenixd` allows browser extension origins (`chrome-extension://*`, `moz-extension://*`,
`safari-web-extension://*`) with `OPTIONS` preflight and `Access-Control-Allow-Origin` echoing
the exact extension origin (`Access-Control-Allow-Headers: Authorization, Content-Type`) on seven
routes only: `/health`, `/api/library/info`, `/api/folder/list`, `/api/folder/create`,
`/api/item/addFromURL`, `/api/item/addFromURLs`, and `/api/item/addBookmark`.
On loopback (loopback peer AND loopback `Host`: `127.0.0.1`, `localhost`, `[::1]`), requests
with a browser extension `Origin` can call these allowlisted routes without a manually pasted
bearer token (zero-config local auto-detection; if an `Authorization` header is supplied, it is
still validated and invalid tokens return `401`). Remote / non-loopback extension requests
(non-loopback peer OR non-loopback `Host`) always require a valid bearer token on `/api/*`.
Every extension request is always untrusted (`trusted = false`) and isolated from Desktop/Mobile
unlocked-folder sessions (`session_id = 0`), so password-locked folders remain hidden and
inaccessible (`403`) to extensions even when unlocked in Desktop or Mobile. Read-Only Mode
(`423 Locked`) applies to all extension writes (`/api/folder/create`, `/api/item/addFromURL`,
`/api/item/addFromURLs`, `/api/item/addBookmark`). Requests carrying multiple `Origin` headers
are rejected with `403`, and all other routes (including `/rpc`, `/mcp`, `/api/server/pairing`,
`/api/item/addFromPath`, `/api/folder/rename`, `/api/folder/delete`, `/api/board/*`, and
trash/permanent-delete routes) reject extension origins with `403`. Regular web origins
(`http://*`, `https://*`, `null`, `file://`) never receive CORS approval and are rejected on
capture and folder-create routes. Extension CORS can be disabled completely by setting
`"disable_browser_extensions": true` in `<data_dir>/server.json`.
The Manifest V3 WebExtension lives under `extensions/browser/`.

## Moodboards

| Route | Body | Reply `data` |
| --- | --- | --- |
| `GET /api/board/list` | — | Array of `Moodboard` objects stored in `<data_dir>/boards.json` (any paired caller). |
| `POST /api/board/save` | `Moodboard` object (at top level or under `board`; omitting `id` generates a new board id) | `{ "board": Moodboard }` |
| `POST /api/board/delete` | `{ "id": string }` | `{ "deleted": Moodboard, "undoable": false }` |

- Moodboards are persisted atomically to `<data_dir>/boards.json` (temp sibling + fsync + rename under a sibling `.boards.json.lock` advisory file lock, outside SQLite).
- **Standalone sticky notes & card opacity:** A `BoardItem` with the sentinel `item_id: "board-note"` (`BOARD_NOTE_ITEM_ID`) represents a standalone sticky note (text stored in `note`, default size `240 × 160` world units) rather than a library item. Every card carries an `opacity` multiplier in `0.0..=1.0` (clamped in desktop UI controls to `0.10..=1.0` via `MIN_UI_OPACITY` so cards stay clickable). Desktop exports visible unlocked boards (including sticky notes, captions, transforms, and opacity) offscreen to PNG or single-page PDF.
- **Locked-folder privacy:** `GET /api/board/list` redacts any `BoardItem` whose `item_id` resolves to an item in a folder currently locked for the caller's session. Standalone sticky notes (`item_id: "board-note"`) do not resolve to a library item ID and are therefore exempt from locked-folder redaction. `POST /api/board/save` rejects explicit references to locked items with `403`, while preserving previously stored locked items unconditionally when updating an existing board (remapping colliding incoming placement IDs rather than dropping locked items). `POST /api/board/delete` returns `403 Forbidden` if the target board contains any item belonging to a currently locked folder.
- **Validation & limits:** Up to 200 moodboards per library and 500 items per board; board and item IDs must be ASCII alphanumeric/`-`/`_` (max 80 bytes); board names must be trimmed with no control characters; notes disallow control characters other than `\n` and `\t`; coordinates, dimensions (`16..=100000`), `viewport_zoom` (`0.05..=16.0`), `rotation_deg`, and `opacity` (`0.0..=1.0`) must be finite; `background_hex` (when present) must be `#RRGGBB` or `#RRGGBBAA`. Invalid payloads and unsupported future `boards.json` schema versions return `400`.
- **Auth, Read-Only Mode, & CORS:** On loopback, `POST /api/board/save` and `POST /api/board/delete` require a bearer token (and in LAN mode all three `/api/board/*` routes require a bearer token). Both write routes return `423 Locked` while Read-Only Mode is enabled. All three `/api/board/*` routes reject browser extension `Origin` headers with `403`.

## Library history

`GET /api/library/history` (Eagle) answers the library paths Suzaku Desktop opened recently,
newest first (`recent_libraries` in `desktop_settings.json`), or `[]` without a settings file.
The paths are local, so it needs the local per-run token; a paired phone gets `403`.

One `phoenixd` serves one library, so there is no `library/switch`: switching libraries is
the desktop's job.
