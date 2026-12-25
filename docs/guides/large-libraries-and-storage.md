# Large Libraries, Performance & Storage

Suzaku was created primarily to solve the lag, UI freezes, and memory blowup that hit traditional media managers once a library grows past tens of thousands of files.

## How Suzaku Stays Fast on 1M+ File Libraries

- **Native Rust + GPU Desktop Engine:** The desktop UI is rendered natively with Rune on Metal (macOS), DirectX 12 (Windows), and Vulkan (Linux) — no Electron or Chromium overhead.
- **SQLite WAL + Covering Indexes:** Metadata, folder memberships, tags, palettes, and undo history live in a WAL-mode SQLite database tuned with covering indexes so folder counts, smart folders, and library metadata stay fast even past 1.5M items.
- **In-RAM Roaring Bitmaps (`phoenix-index`):** Once loaded, filtering by tags, ratings, color bins, folders, favorites, and unseen status runs via Roaring bitmap algebra in memory.
- **Non-blocking Background Work:** Thumbnail loading, EXIF/palette/pHash backfills, and catalog reconciliation run off the UI thread so scrolling and viewing never stall.
- **Exact & Perceptual Deduplication:** BLAKE3 hashes catch byte-identical files, while perceptual hashes (`pHash`) and palette/mean-color grids find near-duplicates and visually similar items.

## Keeping the Database on a Local SSD

When your media lives on a removable USB drive, HDD, or NAS, keeping SQLite journals on that slow disk hurts responsiveness. Suzaku handles this automatically:

- On internal SSDs, `suzaku.db` defaults to `<library>/suzaku/suzaku.db`.
- On removable, rotational, or network drives, Suzaku recommends keeping the active SQLite database on your fast local SSD while periodically saving a portable `suzaku.snapshot.db` copy inside `<library>/suzaku/`.
- Before unplugging a portable drive, run **Library Storage → Save Snapshot Now** (or `suzaku-cli --db /path/to/suzaku.db storage snapshot`).

```bash
# Inspect active storage layout
suzaku-cli --db /path/to/suzaku.db storage status

# Move working DB to local SSD (with portable snapshots back to the library)
suzaku-cli --db /path/to/suzaku.db storage migrate --db-local
```

## Non-Destructive Eagle `.library` Interoperability

- Adopting an Eagle `.library` reads existing items and metadata without copying or modifying originals.
- If you later want to write Suzaku's new items, tags, ratings, folders, or notes back into Eagle's format, close Eagle and choose **Sync to Another App… → Eagle** (or `suzaku-cli sync-to-eagle --dry-run`). Suzaku shows a full preview and writes automatic backups under `<library>/suzaku/eagle-sync/backups/` before modifying any Eagle metadata.

For full technical details, see [Library storage, folder import and outgoing sync](../design/library-storage-and-eagle-sync.md).
