# Library storage, folder import and outgoing sync

The desktop, server and CLI use `phoenix_db::layout`. File imports run in the desktop. The write-back engine lives in `phoenix_eagle::sync_back`. See decisions D38 and D45.

## Import a folder

With **Images** open, dropping `cute/` creates **Images → cute**. A file in `cute/poses/` lands in **Images → cute → poses**. Picking folders has the same effect. In a view without a target folder, each dropped folder appears at the top level.

- An existing sibling with the same name is reused. The comparison uses SQLite `NOCASE`, which folds ASCII letters. The summary reports merges. A duplicate file can acquire an additional folder membership.
- The tree includes empty folders and all traversed levels. A failed parent blocks its descendants. The importer reports read and creation errors. A blank or invalid Unicode folder name skips that branch and leaves its files in place. Rename the folder to retry.
- The walker skips hidden children, symbolic links and Windows reparse points. Loose files go directly into the target folder. Auto-Import still watches for individual files.
- In the desktop window, a worker walks the tree and commits each file separately. If the target disappears, that file fails and Suzaku removes the unfiled copy. Completed files stay imported. A finished import of up to 20,000 files is one Undo step: Undo moves its files to the Trash and removes the folders it created that hold nothing else; Redo restores them. Auto-Import adds no Undo step. The CLI adopts existing libraries and the server accepts individual uploads.

## Work with an original

Right-click an item in the grid, the viewer, a comparison pane or the filmstrip. **Open in Default App** opens the original. **Open In…** lets you pick an application. Locate a file with **Show in Explorer** on Windows, **Show in Finder** on macOS or **Show in Folder** on Linux. A missing original cannot be replaced by its preview for these commands.

The menu also offers rating, favorites, tags, copy, filing, export and **Move to Trash**. **Restore** replaces the trash command when browsing Trash. Moving removes the current folder membership. Adding preserves it. Batch actions show the selection count where applicable.

## Data locations

| Location | Contents |
| --- | --- |
| `<library>/suzaku/` | `library.json`, the two path indexes `folder_covers.idx` and `thumb_paths.idx`, `uploads/`, `staging/`, `exports/`, `funscripts/`, and `eagle-sync/` for run state and backups |
| Database | `suzaku.db` and its SQLite sidecars by default in the library data folder. The database includes edits, folder and tag assignments, script choices, undo and pending outgoing sync records. |
| When the active database stays on this machine | The library carries `suzaku.snapshot.db`. The local `storage.json` records the active database directory and filename for that library. |
| Per-user data | Desktop and server settings, credentials, device settings, video resume state, server lock and log, installed plugins, local models, and the fast tile cache under `cache/<id>/` |

The per-user folder is normally `%LOCALAPPDATA%\Suzaku`, `~/Library/Application Support/Suzaku` or `$XDG_DATA_HOME/suzaku`. A legacy installation can retain its earlier location. An unlinked database keeps its adjacent data directory.

When Suzaku identifies an internal solid-state drive, it defaults to keeping the database in the library. On removable, USB, rotational, network or unclassified drives, it recommends local storage. New desktop adoptions then use a local per-library directory. A first migration also keeps the old database in place when a per-user settings directory is available. Linux reads the drive type from `/proc/self/mountinfo` and sysfs. Windows uses the volume type and storage-device queries. macOS uses `statfs` and the IOKit registry, where an APFS volume reports the physical disk under its container. External USB and Thunderbolt disks count as removable. Mounted disk images stay unclassified. The desktop **Library Storage** setting stages a location change for the next launch. Existing locations stay in effect.

### Migrate or move a database

The launch worker and server prepare the layout before opening the database. Before upgrading an older installation, quit the desktop and background server and update the desktop, server and CLI together. Older binaries can ignore the database leases. Close other windows and quit the background server before deliberately moving a database.

1. Acquire the migration and server locks, the writer lock and exclusive database leases. Checkpoint and truncate the WAL. A busy database stops the move.
2. Check available space for the outstanding copies. Copy the library data and, if requested, the database to unique temporary files. Verify length and BLAKE3 before publishing each copy. Matching copies can be reused. A different destination database or leftover journal blocks replacement. Check the copied database version and item count without creating journals.
3. Record any local override before publishing the library manifest. The manifest commits the migration.
4. Set aside the previous files under `pre-library-migration-<time>/`. A later database move uses `pre-db-move-<time>/`. A `library-moved.json` record lets an older launch path find the active database.

Retry an interruption before the manifest by reopening. An interruption after that point can leave extra copies in the old directory. A launch through the old path follows its move record even when an older program recreated a file there. A deliberate move back archives the previous record under `pre-db-return-<time>/`. A damaged manifest, invalid move record or unavailable configured database produces an error. Reconnect the drive or recover the intended database before retrying. The copy check compares the flushed file contents as returned by the operating system. It cannot diagnose latent media faults.

Use `storage status` to find the active database from a previous launch path. Inspection follows recorded moves without applying a pending move or restoring a snapshot. The CLI rejects inactive copies for outgoing sync and snapshot creation. Use `storage set-db-location` to move a healthy database back. To recover from damage, quit all clients and the server, preserve the current database and its journals together, and restore a verified backup at the configured location with its matching library data. A pre-move backup contains no later edits. A local migration that kept its database in place backed up only the files it moved.

The CLI provides the following operations. Replace the path and select the operation you need.

```sh
suzaku-cli --db /path/to/suzaku.db storage status
suzaku-cli --db /path/to/suzaku.db storage migrate --db-local
suzaku-cli --db /path/to/suzaku.db storage set-db-location --dir /local/fast-volume/catalog
suzaku-cli --db /path/to/suzaku.db storage set-db-location --in-library
suzaku-cli --db /path/to/suzaku.db storage snapshot
suzaku-cli --db /path/to/Photos.library/suzaku/suzaku.db storage restore-snapshot
```

### Portable snapshots

For a local database the server checks after one minute and then every 30 minutes. A desktop window checks after two minutes and then every 30 minutes if no server owns the schedule for that database. Closing or hiding a window does not request a copy. Before disconnecting the library, choose **Library Storage → Save Snapshot Now** or run `storage snapshot` and wait for it to finish.

Automatic checks skip an unchanged database. For a changed database up to 256 MiB, the minimum time between copies is 30 minutes. Above 256 MiB it is two hours and above 1 GiB it is six hours. A missing snapshot or a previous owner’s snapshot is replaced on the first successful check. Manual snapshots bypass these intervals.

The SQLite backup API copies a pinned read transaction including its WAL changes to a local temporary file. The read ends before Suzaku copies the result to the library drive, so a slow drive does not hold up later WAL checkpoints. A lock serializes snapshot writers. Leave space for one full temporary copy on the local disk and another alongside the previous snapshot in the library. Suzaku checks the available space, database version and item count, flushes the temporary file and checks the library manifest before publishing the copy. The snapshot time records the beginning of the copy, so later edits remain eligible for the next snapshot.

To take a portable library to another computer, finish a manual snapshot and quit the previous desktop and server. On a computer with no local override, open the library folder. When the live database is missing, the desktop shows the age of the snapshot. Choose **Restore Snapshot** to make that copy active. **Retry** only checks again. The CLI equivalent is `storage restore-snapshot` with the missing in-library database as its target. The server never makes this decision. A missing configured local database requires recovery. A snapshot with a journal is refused.

Restoration checks the location again under exclusive locks, verifies the copied database and binds it to the current library folder. The restored catalog and manifest receive a matching identifier. This prevents the previous machine from resuming on an older local database or replacing the snapshot, even after the new owner moves its database off the library drive. A snapshot cannot merge two histories. Keep the previous database and journals for any edits that were made after the snapshot. If publication was interrupted between the database and the manifest, preserve both copies and the snapshot before recovering. Mismatched identifiers stop startup.

## Sync to another app

Use **Sync to Another App… → Eagle** from the app menu, command palette or Library Storage settings. Ordinary browsing, edits, imports and incoming sync leave the source application's files alone. This outgoing action writes Eagle's format in place.

1. Close Eagle. Suzaku checks the process list, local API port 41595 and recent root metadata writes. A failed process lookup blocks the write. During a long run it checks for Eagle again at ten-second intervals between items and after staging uploads, and just before publishing root metadata, the timestamp index or a new tag file.
2. Review the preview. It counts new, changed and deleted items, folders, tag groups, skipped items and conflicts. Each item category retains up to 200 examples. The separate warning about unimported changes stops counting at 100,000.
3. If Eagle has newer changes, **Import First** runs incoming sync. **Review Sync…** prepares a preview that can merge folders and tag groups while skipping conflicting item edits and deletions. **Review Replacements…** shows a separate preview that includes those edits and deletions. Check the counts and examples, then choose **Sync and Replace** to apply them or **Skip Conflicts** to leave those items alone. Suzaku remembers the exact root metadata it last imported or wrote and warns if a pending merge would replace a changed file. Older databases use folder modification times until a baseline is available. **Full Check** compares all items and can be slow on a hard drive.
4. Confirm. The desktop rechecks the active library and database version. Before writing root metadata, the engine checks the previewed folder and group changes, deletion list, root metadata and timestamp index. It then verifies each proposed item edit against the preview as it reaches that item. An upload check uses its path, size and modification time. A mismatch stops the run and requires another preview. Earlier writes may have completed.
5. Cancel between items if needed. Run the same action again to continue. The progress record keeps the initial backup set and pending timestamps.

For the CLI, preview explicitly with `suzaku-cli --db /path/to/suzaku.db sync-to-eagle --dry-run`. Omitting `--dry-run` starts the write. Use `--full` for a full check. The option `--allow-eagle-newer` permits a merge despite unimported changes, including folder and tag group changes. Add `--overwrite-conflicts` to also replace conflicting item edits and send eligible conflicting deletions to Trash. Preview both flags together before writing. The optional `--keep-backups N` prunes older backup sets after the run.

The separate `export` command targets an independent directory. It refuses the adopted library and its subdirectories. Original files and thumbnails use portable filenames, while display names stay intact in metadata. A filename that would replace `metadata.json` or an invalid extension stops the full export before it starts. Copy and hardlink modes require an empty destination and refuse to replace an existing asset.

### Changes and recovery

Database triggers queue each edited item once in `eagle_dirty`. Additional confirmed tags on a queued item leave that entry untouched. A concurrent edit stops outgoing sync before it can clear the queue for that batch. The initial comparison also considers recorded edits and tags dating from before tracking. A removed tag or folder change from that earlier period can require a full check. The engine compares actual values before writing a candidate.

Incoming sync (desktop, CLI scan or cache import, and the server's adoption) merges each existing item with one rule. Eagle's confirmed tags and folder memberships win, except for tags and memberships the user added or removed in Suzaku that Eagle has not received yet. Suzaku-only folders, pending tag suggestions and fields edited in Suzaku always stay. A tag that Eagle confirms replaces a pending suggestion for the same tag. Triggers record each unsent relation edit in `eagle_tag_edits` or `eagle_folder_edits`. A record expires when an import finds Eagle already agreeing with it, or when outgoing sync writes the item (or finds it equal) and clears its queue entry. After that, later Eagle edits win again. Rewriting an item's tags and folders during an import records no edits and does not queue it for outgoing sync. An item that still has unsent edits stays queued. Incoming sync never brings back an item hard-deleted in Suzaku. Purged trash comes back only when Eagle has the item live. Upgrading from a version without these records seeds additions for items still queued for outgoing sync: their confirmed tags not imported from Eagle and their Eagle folder memberships. Before the first outgoing sync, every such tag counts. Tag or folder removals made before the upgrade (or while an older version had replaced the triggers) are not recorded. The first import afterwards lets Eagle's list win for them. An older version that opens the same catalog keeps the new triggers. Its imports do not set the import marker and its outgoing sync does not clear records, so both leave records that match Eagle. The next import here expires them unless Eagle changed the same tag or folder again in between.

The CLI can suspend tracking during an initial import into an empty database with exclusive access. Importing a cache this way also defers search indexing. With another window open, both sets of triggers stay active. A failed import restores them. If the process stops unexpectedly, the next writable open restores tracking and rebuilds search when its triggers are missing.

For each existing item, Suzaku compares the file and index timestamps to the imported version. This also catches changes older than the newest timestamp elsewhere in the library. If a field to be replaced has an unfamiliar format, Suzaku skips the item. The timestamp index can omit older items. When publishing an index without an `all` count, Suzaku counts item directories in `images/`. You can cancel that count and resume later. An index with a recorded total avoids the directory scan.

When an item is permanently removed from Suzaku, `eagle_deleted_versions` keeps the last Eagle version that Suzaku read for that item. Outgoing sync checks the item file and the timestamp index against this version, including changes below the library-wide watermark. Changes require review before sending that item to Eagle’s Trash. The table `eagle_sync_deferred_deletions` keeps skipped conflicting deletions eligible after an unrelated sync. Deletions without a verifiable version, including older deletion records and uploads that never reached Eagle, are always skipped.

The writer locks its run state and rejects unsafe paths and linked destinations. It saves files before their first rewrite under `eagle-sync/backups/<timestamp>/library/`. Metadata is replaced through unique temporary files. New items are assembled in temporary directories under `images/`, with metadata written last, then renamed into place. The run marker `eagle-sync/run.json` and the SQLite table `eagle_sync_pending` allow an interrupted run to resume. A retry counts each new item once. Individual files publish atomically. A cancelled run may already have published earlier items.

For new and renamed items the name in Eagle’s metadata matches the portable filename. Suzaku keeps its original display name. A rename looks for the original by its current filename, then by extension if there is only one clear match. Missing or ambiguous originals are skipped. Changes in capitalization use an intermediate filename.

Each backup set records intended filename changes in `renames/<id>.json` before moving the original or its thumbnails. A retry checks which moves already happened against the item directory. To recover a completed rename manually, quit both apps and the server, preserve the current library, then work in `images/<id>.info/` on a copy. Read the batches from last to first, and each batch’s moves from last to first. Rename each `to` back to its `from`, including any temporary name. Verify the filenames and sizes first and stop if a destination is occupied or a file does not match. Restore the corresponding backed-up metadata after reversing the moves. For an interrupted run, retry the sync first. An intended move might never have happened. A metadata backup alone does not undo file moves or remove newly added media.

Before publishing a new directory, Suzaku records the backup set, item identity and metadata digest in `eagle_sync_publishing`. If the process stops before its catalog update commits, both preview and retry check that record and compare BLAKE3 hashes of the two originals. Only verified copies can be resumed. A local rename or rating change can then be applied to that copy. A different file, a linked original or missing proof always blocks that upload. The catalog version is checked under the SQLite write lock before saving progress, so an edit from another connection can stop the run and require a fresh preview.

| Data | Behavior |
| --- | --- |
| Existing items | Update changed names, tags, folder references, trash status, URL, annotation, rating and timestamps. Rename the matching payload and thumbnail when needed. Fill missing dimensions and duration where available. Keep existing palettes, unknown keys and unrecognized tags and folder IDs. |
| Comments | Merged per comment. Suzaku's pending adds, changes and deletes (edit bit 64) are applied to Eagle's current `comments` array, so comments added in Eagle meanwhile stay. Items without pending changes keep Eagle's array. See [item comments](item-comments.md). |
| New items | Create `images/<id>.info/` with an independent copy of the original, a PNG thumbnail when possible, and `metadata.json` including dimensions, duration, palette percentages and file times where available. This needs space for a second copy of each new original. |
| Deletions | Use Eagle's trash flag for deleted items, including eligible retained tombstones since the last sync. The outgoing operation does not purge originals. |
| Root metadata | Merge folders in Suzaku order, descriptions, folder colors and tag groups. Preserve unknown metadata, smart folders, quick access and tags belonging to multiple Eagle groups. A moved child appears once, even when its old parent remains in Eagle. Ambiguous folder IDs, cycles and excessive nesting stop the write. Update `mtime.json` with item timestamps and the new-item count. Initialize `tags.json` only if missing. |
| Kept in Suzaku | Image edit instructions, favorites, seen flags, content ratings, suggestion provenance, script links, undo history and Suzaku smart folders. Folder and tag-group deletions and folder cover choices do not propagate. |

Suzaku stores color shares as fractions. When importing a palette with any value above 1, it treats the whole palette as percentages, including small values such as 0.5%. Palettes with every value at or below 1 are interpreted as legacy fractions. New files and standalone exports use percentages to two decimal places. Existing catalog rows keep their previous values until the item is imported again.

The CLI round-trip test adopts a sample library, edits it, adds an item, writes back and imports into another database. It checks palette shares on the new item as well as tags, folders and other editable metadata. Further tests cover Eagle 4 fixtures, cancellation, restart, counts, conflicts, collisions and unsafe paths. These tests check the file format. They do not establish compatibility with every version of the Eagle application.
