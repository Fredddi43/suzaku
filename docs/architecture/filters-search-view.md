# Filters, search scope, image search, View & Layout, Always on Top

How the desktop filter strip, the search box and the View popover work, and where each part
lives. Everything described here is built.

## One query, two back ends

`LiveQuery` (`library.rs`) is the cache key of every snapshot. Besides the classic
`phoenix_core::Filter` it carries `extra: filters::ExtraQuery`:

| Predicate | Field |
|---|---|
| search scope | `scope` (name, folder name, folder description, extension, tags, URL, notes, OCR text) |
| date added / modified | `added`, `modified` (`[from, to)` windows in **local** days, see *Dates* below) |
| file size, width, height, duration | `size_bytes`, `width`, `height`, `duration_ms` (`Span`, both ends optional) |
| ratio | `ratio` (panorama preset or a custom `width ÷ height` window) |
| exact stars | `rating_set` (bit `n` = rated `n`, bit 0 = unrated) |
| custom colour | `custom_color` (hex + tolerance → OKLab palette bins) |
| folders | `folders` (a folder and its subfolders) |
| URL / note | `has_url`, `url_text`, `has_note`, `note_text` |
| camera EXIF & GPS | `exif` (camera/lens text, ISO/aperture/focal-length/exposure spans, `has_gps` / `has:gps`, `gps_bbox` / `bbox:minLat,minLon,maxLat,maxLon`) |
| image search | `similar` (ranked ids, best first) |

Both evaluators exist and are tested against each other
(`extra_predicates_agree_between_sql_and_the_fast_catalog`):

- **In RAM** (`fast_catalog_extra.rs`): bitmap algebra for ratings, colour bins, folders, has-URL
  and has-note; a parallel column scan over only the surviving slots for dates, sizes,
  resolution, duration and ratio. The catalog gained `duration_ms`, `has_url`, `has_note` and
  folder descriptions. URL and note keywords are resolved against SQLite (trigram index, or
  `LIKE` under three characters) by `LiveLibrary::resolve_extra_hits` before the catalog runs.
- **SQL** (`library.rs::push_extra_sql`, `push_text_sql`): the same predicates for the warm-up
  window while the catalog loads.

**Colours.** A palette swatch counts towards an item when it is the dominant one (`rank 0`) or
covers at least 10 % (a ratio above 1 is a percentage, as Eagle libraries store it). It matches a
bin through its stored `oklab_bin` or, unless it is a placeholder (black RGB with a real stored
bin), through the bin computed from its RGB. The SQL path gets the RGB-derived values from two
scalar functions registered on every read connection (`srgb_bin`, `rgb_bucket`), so custom
colours, hue buckets and inspector swatch clicks answer the same on both back ends
(`colour_filters_agree_on_adopted_eagle_palettes`). Schema v9 (migration 0009) stores the same
values in `item_palettes.exact_bin` / `hue_bucket`, both indexed, so the SQL path reads the
palette table through indexes instead of scanning it (`colour_filter_sql_reads_the_palette_table_through_its_indexes`).
The desktop fills the two columns in the background when a library is attached
(`LiveLibrary::backfill_palette_keys`); a row still NULL (written since by the daemon, the CLI or
the Eagle sync) is answered the slow RGB way, so the answer never depends on the backfill.

**Date modified.** SQL stamps `items.modified_at_ms` on every edit (rating, favourite, seen,
trash, tags, filing); every catalog patch for such an edit calls `FastCatalog::touch_modified`
(`date_modified_in_the_catalog_follows_every_sql_bump`; the Actions engine's catalog check also
compares the stamps and the Date Modified order). Width / height filters read the real pixel
size of items whose longest side exceeds 65 535 px, not the scaled layout dimensions.

Queries with scan or text predicates (`ExtraQuery::needs_worker`) never take the instant
UI-thread path; they run on the query worker like FTS searches. Smart-view snapshot caching is
skipped for any query with an extra predicate.

## Dates

Date filters work in **local calendar days**. "Today" is 00:00–24:00 in the machine's time zone
(in Tokyo, 00:00–24:00 JST, not 09:00–09:00); a custom range is local midnight to the end of its
last (inclusive) day, and a day's length follows daylight saving. The Date added / modified
columns on tiles, the chips and the custom-range fields all show the same local dates.

A preset (Today, Yesterday, Last 7 / 30 / 90 days, Last 12 months) is *relative*: what is stored
(in the chip and in a Smart Folder) is the preset, and `LiveQuery` resolves it against the clock
every time it is built (`ExtraQuery::resolved`). A chip left up past midnight, and a saved "Last
7 days" Smart Folder opened next month, therefore always mean the current window; while one is
active the app re-runs the query when the local day changes. A custom range is absolute.

## Search scope

`SearchScope` (persisted as `prefs.search_scope`, edited in the dropdown on the search box) selects
which fields free text searches: `name`, `folder_name`, `folder_description`, `extension`, `tags`,
`url`, `notes`, and `ocr_text`. The default enables `name`, `tags`, `url`, `notes`, and `ocr_text`
(locally extracted image text from schema v23/v24 `item_ocr`, with Apple Vision on macOS, Windows
OCR on Windows, and Tesseract on Linux). The extension scope reads `.jpg` as `jpg` on both back
ends, and a lone `.` names no extension. The scope is enforced across the FTS5 column filter
(`{name url} : "…"`), the in-RAM tag-name union, the in-RAM name and folder / extension matching,
the `item_ocr` index, and the SQL `LIKE` fallback. Under three characters the trigram index cannot
answer for URL and notes, so those fields only match from three characters. The Eagle-style
"Annotation" and "Notes" are one field here (`items.annotation`). The notes scope (and the note
keyword filter) also matches item comment text (`item_comments`, trigram FTS from three characters,
`LIKE` below that); see [item comments](../design/item-comments.md).

Query syntax also supports indexed GPS EXIF predicates from `item_exif` (`gps_lat`, `gps_lon`,
`gps_alt_m`, schema v25): `has:gps`, `-has:gps`, and WGS-84 bounding boxes
`bbox:minLat,minLon,maxLat,maxLon` (intersections tighten when repeated).

## Filter strip

`header.rs::filter_bar` draws `Color`, `Tags`, `Folder`, `Shape`, `Rating`, `Types`, the quick
`Unseen` / `Favorites` toggles and `+`. Each opens its popover from `filter_ui.rs`
(`filter_popover_open` is still the single "a filter popover is open" flag; `FilterUi::kind`
says which). Active filters without a button of their own are pinned in front as removable
chips (`pinned_active_chips`).

- **Tags**: include (click), exclude (right-click or the `−` button), Any / All matching, search
  over the tag vocabulary (≤ 60 ranked rows; the per-tag counts are taken once, off the UI
  thread, when the picker opens, never per keystroke), and the `Untagged`
  switch. Schema v26 adds **hierarchical parent-child tags** (`tags.parent_id`), manageable via
  drag-and-drop in the sidebar tag tree or `POST /api/tag/parent`; standard `tag:<name>` / `#<name>`
  and `-tag:<name>` filters expand recursively to include/exclude descendant tags, while
  `exact_tag:<name>` / `-exact_tag:<name>` match direct assignments only. The one tag filter state
  is `state.filter.tags`; `tag_filter_*` methods on `DesktopState` edit it (the Quick Switcher uses
  the same methods). A Smart Folder saves the whole tag filter — included tags, excluded tags,
  Any / All and `Untagged` — and applying it restores all of it. Eagle's "Equals" mode is not built.
- **Color**: nine hues, a 16-colour palette, a custom hex colour and a tolerance stepper.
- **Folder**: search-first picker (top-level folders when empty), several folders allowed.
- **Shape**: portrait / landscape / square, panorama, ratio presets and a custom ratio.
- **Rating**: at least N stars and an exact multi-select (including unrated).
- **Types**: media kinds and the file formats with counts.
- **`+`**: date added, date modified, file size, dimensions, duration, note, URL, the quick
  flags, Save as Smart Folder and Reset All.

Saved Smart Folders sit in the sidebar. A row's context menu offers Open, Rename…, Update from
Current Filter and Delete. Delete asks first and removes only the saved filter. Delete and Update
are steps on the desktop Undo stack, so their toast offers Undo; undoing an Update brings back the
old filter and keeps the current name. Save, Rename, Update and Delete all write the list to the
library. When a write fails, the in-memory list rolls back and the toast reports the error instead
of a success.

## Image search

`image_search.rs`. Pick a file, drop one on the panel, paste a clipboard image (`Ctrl+V` while
the panel is open) or start from the selected item. The library stores no embeddings and no
thumbhashes; images do get a stored perceptual hash (`items.phash`, see Duplicate Finder below)
but older items may not have one yet, so ranking uses what every item has: candidates from the
query's dominant palette bins (in RAM: every item sharing a bin is ranked by how close its bins
are, the aspect ratio breaking ties, and the best 12 000 go on, so nothing is sampled and an exact
duplicate cannot be thinned out of a large library), area-weighted OKLab palette distance from
one batched SQLite read, then for the best 480 the cached thumbnail's perceptual hash and an
8 × 8 colour grid. It runs on a worker thread (decodes on a small private pool, not the global
one) and lands as `ExtraQuery::similar`, so it combines with every other filter. A newer search,
clearing the result or Reset All cancels a running one (a generation checked between stages and
per decoded thumbnail). While the in-memory index is loading or being rebuilt after an edit the
search answers "index busy, try again", never "no similar items". Results show on All Items; clearing them goes back to the folder or view
they replaced. `Search by Image` is also a command-palette action.

## Duplicate Finder

`library.rs` (`find_duplicate_groups`, `find_similar_groups`) and the `duplicates_view` in
`grid.rs`. Two modes:

- **Identical**: items with the same BLAKE3 content hash, then items sharing size, dimensions and
  extension (a "very likely" match for items without a content hash).
- **Similar**: images whose 64-bit DCT perceptual hashes (`items.phash`) lie within the chosen
  sensitivity's Hamming radius (Strict 3, Balanced 6, Loose 10 bits), clustered as connected
  components by the MIH engine in `phoenix_media::hash`. It finds resized, re-encoded and
  recompressed copies. The largest version (most pixels, then bytes) comes first in each group,
  so Keep First keeps it. Videos are never clustered by perceptual hash.

New imports and daemon uploads are hashed on ingest (`phoenix_media::ingest::probe_image`, from
the 512 px thumbnail it writes). Everything else (adopted or synced Eagle items, older imports)
is hashed by a background backfill (`library/phash_backfill.rs`) from the stored thumbnail, in
the same hash space: small batches off the UI thread, bookkeeping commits that keep the warm
catalog, paused while the catalog builds. It starts when a library opens and again when a
Similar scan finds unhashed images; a restart resumes from whatever is still unhashed, and an
item whose thumbnail cannot be decoded is tried once per session and then left out. The Similar
summary says how many images are still being analyzed.

## View & Layout

`header_menus.rs::view_popover`: layout (Grid / Justified / Masonry / List), thumbnails
(Speed / Quality), sort and direction, and Show: name, item info (dimensions, size, date,
duration, rating), extension in the name, extension label badge, annotation, subfolder contents,
plus sidebar, inspector and Refresh. It replaces the old layout switcher, captions toggle and
sort button in the toolbar; the zoom slider stays. The options persist in `prefs.view`. A
settings file written before the Item info switch existed (no `view.show_item_info`) with
captions off keeps the info line off too (`DesktopPreferences::from_json`).

**Columns.** `+` always means more columns: the header slider's right end, `Ctrl+=` / `Ctrl+Plus`
(*More Columns*) and the View menu / palette entries. `Ctrl+-` is *Fewer Columns*. Both are
rebindable; bindings saved under the pre-release names `GridZoomOut` / `GridZoomIn` keep their
meaning.

- **Speed** snaps each aspect ratio to a coarse step before packing (justified rows and
  masonry), so rows keep a stable shape; **Quality** uses the real ratios.
- **Annotation** lines come from `annotation_cache.rs`: drawing a tile registers its id and the
  poll hook fetches missing notes in one batched read off the UI thread. Every note write (edit,
  undo, redo, an action run, an Eagle sync) clears the cache and bumps its generation, so a fetch
  that started before the write cannot refill it with the old text.

## Always on Top, Window Opacity & Click-Through Overlay

`window_pin.rs` keeps the main window's `rune::WindowHandle` (from `App::on_window`, which also
re-applies Always on Top and persisted opacity every time the native window is created) and
controls three layered overlay features:

- **Always on Top** (`prefs.always_on_top`): toggled from the title bar, moodboard toolbar,
  View menu, and command palette via `handle.set_always_on_top`.
- **Window Opacity** (`prefs.window_opacity`, clamped to `0.2..=1.0`, default `1.0`): adjusted
  via the moodboard toolbar slider (live preview on drag, persisted once on pointer release),
  View menu, command palette, and rebindable shortcuts (`Alt+Shift+Up` / `Alt+Shift+Down`).
- **Click-Through Overlay** (transient `state.click_through`, never persisted across restarts):
  lets mouse clicks pass through the window while floating above drawing or 3D apps, toggled from
  the moodboard toolbar, View menu, command palette, or `Alt+Shift+T`.

**Platform backends:**

- **Windows** (`phoenix_media::win_overlay` + `handle.set_click_through`): uses winit's
  `IGNORE_CURSOR_EVENT` flag alongside `WS_EX_LAYERED`, `SetLayeredWindowAttributes(LWA_ALPHA)`,
  and `WS_EX_TRANSPARENT` (rolling back `GWL_EXSTYLE` on error), plus an idempotent
  `window_pin::reconcile()` pass from `on_poll` so winit style rewrites after Always on Top,
  fullscreen, or maximize/restore never strip layered styles.
- **macOS**: uses `NSWindow::setAlphaValue` and `NSWindow::setIgnoresMouseEvents` via
  `objc2-app-kit`.
- **Linux X11**: sets/clears `_NET_WM_WINDOW_OPACITY` (`CARDINAL`) and the X11 SHAPE input
  region over a reusable `x11rb` connection, checking every request with `.check()` and calling
  `conn.sync()` before reporting success.
- **Linux Wayland**: compositors ignore client window levels and opacity; `on_window` marks
  overlay controls unsupported so the UI disables them, displays `100%`, and never traps input.

**Safety guards & system tray escape hatch (`tray_app.rs`):**

- Click-through is refused without a live native window, while fullscreen, while password-locked,
  without a live tray icon, or (on Linux) without a registered D-Bus `StatusNotifierWatcher`
  host (`phoenix_media::tray_host`). If the Linux tray host disappears while active, polling
  disables click-through automatically.
- Turning Always on Top off, entering fullscreen, recreating the window, or engaging password
  lock disables click-through. If a native disable call fails, `click_through` stays armed so
  the escape hatch remains clickable.
- The native system tray exposes a checked `Click-Through Overlay` item
  (`TrayCommand::DisableClickThrough`, allowed even while password-locked) and activating the
  tray icon (`TrayCommand::Open`) always retries native click-through disable unconditionally.
