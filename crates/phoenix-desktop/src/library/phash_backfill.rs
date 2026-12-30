//! Perceptual-hash backfill: fills `items.phash` for images that entered the library without
//! one (adopted from Eagle, synced in, or imported before ingest hashed them).
//!
//! New imports and daemon uploads are hashed on ingest by `phoenix_media::ingest::probe_image`;
//! this backfill hashes the rest from each item's stored thumbnail (or a small original that has
//! none) with `phoenix_media::ingest::item_phash_file`, which works in the same hash space, so the
//! Duplicate Finder's Similar mode clusters items regardless of which path hashed them.
//!
//! It is resumable by construction: every batch commits its hashes, and a run only ever looks at
//! rows whose `phash` is still NULL, so a restart picks up where the last run stopped. Within a
//! run it walks the table by id, and an item whose thumbnail is missing or undecodable is
//! remembered for the session: later runs skip it and the unhashed count leaves it out, so it is
//! never decoded again until the next launch (its thumbnail may exist by then). The writes are bookkeeping commits (no column the catalog
//! indexes changes), so the warm catalog stays valid while it runs.

use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use phoenix_core::Result;
use rayon::prelude::*;
use rusqlite::params;

use super::{
    LiveLibrary, PALETTE_BACKFILL_MAX_RETRIES, PALETTE_BACKFILL_RETRY_BASE,
    PALETTE_BACKFILL_RETRY_MAX, is_transient_sqlite_error, open_read_only, storage_err,
};

/// Images hashed (and written in one transaction) per backfill step.
pub(crate) const PHASH_BACKFILL_BATCH: usize = 32;
/// The shortest pause between two backfill steps, so UI writes and catalog queries always get
/// in between.
const PHASH_BACKFILL_PAUSE: Duration = Duration::from_millis(50);
/// Run a passive WAL checkpoint from a dedicated connection after this many pHash backfill writes.
const PHASH_BACKFILL_CHECKPOINT_EVERY: usize = 8;

/// The media kinds the backfill hashes (SQL list). Videos are never clustered by pHash.
const HASHABLE_KINDS_SQL: &str = "('image', 'animated_image')";

/// What one backfill step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PhashStep {
    /// Candidates looked at (hashed, given up on now, or skipped as given up earlier).
    pub(crate) scanned: usize,
    /// Candidates actually decoded this step (not skipped as given up earlier).
    pub(crate) decoded: usize,
    /// Rows that got a hash.
    pub(crate) hashed: usize,
    /// The id to continue after.
    pub(crate) last_id: i64,
}

/// A small private pool for the thumbnail decodes, so the backfill never queues behind (or in
/// front of) the catalog's own work on the global rayon pool.
fn decode_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .thread_name(|i| format!("suzaku-phash-{i}"))
            .build()
            .expect("phash decode pool")
    })
}

impl LiveLibrary {
    /// Active images that have no perceptual hash yet and that the backfill has not given up on
    /// this session (shown while Similar mode is incomplete).
    pub fn count_unhashed_images(&self) -> u64 {
        self.count_unhashed_images_excluding(&[])
    }

    /// Active images outside `excluded_folders` that have no perceptual hash yet and that the
    /// backfill has not given up on this session. Uses a dedicated read-only WAL connection so
    /// duplicate scans never contend with `aux_conn`.
    pub fn count_unhashed_images_excluding(
        &self,
        excluded_folders: &[phoenix_core::FolderId],
    ) -> u64 {
        let failed: Vec<i64> = self
            .phash_failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect();
        let Ok(conn) = open_read_only(&self.db_path) else {
            return 0;
        };
        if excluded_folders.is_empty() {
            let total = conn
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM items WHERE phash IS NULL AND trashed_at_ms IS NULL
                         AND kind IN {HASHABLE_KINDS_SQL}"
                    ),
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .map_or(0, |n| n.max(0) as u64);
            let mut given_up = 0u64;
            for chunk in failed.chunks(500) {
                let marks = vec!["?"; chunk.len()].join(",");
                given_up += conn
                    .query_row(
                        &format!(
                            "SELECT COUNT(*) FROM items WHERE id IN ({marks}) AND phash IS NULL
                             AND trashed_at_ms IS NULL AND kind IN {HASHABLE_KINDS_SQL}"
                        ),
                        rusqlite::params_from_iter(chunk.iter()),
                        |r| r.get::<_, i64>(0),
                    )
                    .map_or(0, |n| n.max(0) as u64);
            }
            return total.saturating_sub(given_up);
        }
        let locked_ids: Vec<u32> = excluded_folders.iter().map(|f| f.0).collect();
        let Ok(locked_json) = serde_json::to_string(&locked_ids) else {
            return 0;
        };
        let total = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM items i WHERE i.phash IS NULL AND i.trashed_at_ms IS NULL
                     AND i.kind IN {HASHABLE_KINDS_SQL}
                     AND NOT EXISTS (
                         SELECT 1 FROM item_folders lif
                         WHERE lif.item_id = i.id
                           AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?1))
                     )"
                ),
                [&locked_json],
                |r| r.get::<_, i64>(0),
            )
            .map_or(0, |n| n.max(0) as u64);
        let mut given_up = 0u64;
        for chunk in failed.chunks(500) {
            let marks = vec!["?"; chunk.len()].join(",");
            let mut sql_params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
            for id in chunk {
                sql_params.push(id);
            }
            sql_params.push(&locked_json);
            given_up += conn
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM items i WHERE i.id IN ({marks}) AND i.phash IS NULL
                         AND i.trashed_at_ms IS NULL AND i.kind IN {HASHABLE_KINDS_SQL}
                         AND NOT EXISTS (
                             SELECT 1 FROM item_folders lif
                             WHERE lif.item_id = i.id
                               AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?))
                         )"
                    ),
                    rusqlite::params_from_iter(sql_params),
                    |r| r.get::<_, i64>(0),
                )
                .map_or(0, |n| n.max(0) as u64);
        }
        total.saturating_sub(given_up)
    }

    /// Whether the backfill gave up on `id` this session.
    #[cfg(test)]
    pub(crate) fn phash_failed_for_test(&self, id: i64) -> bool {
        self.phash_failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
    }

    /// One backfill step: up to `batch` active images with no hash and an id above `after` are
    /// hashed from their stored thumbnails (no lock held while decoding) and written in one
    /// bookkeeping transaction. `None` once no candidate is left above `after`.
    ///
    /// Uses a dedicated read-only connection so foreground UI/detail reads on `self.aux()` are
    /// never blocked behind background candidate scans.
    #[cfg(test)]
    pub(crate) fn backfill_phash_step(
        &self,
        after: i64,
        batch: usize,
    ) -> Result<Option<PhashStep>> {
        let read_conn = open_read_only(&self.db_path)?;
        self.backfill_phash_step_on(&read_conn, after, batch, false)
    }

    fn backfill_phash_step_on(
        &self,
        conn: &rusqlite::Connection,
        after: i64,
        batch: usize,
        wait_catalog_before_commit: bool,
    ) -> Result<Option<PhashStep>> {
        if self.is_read_only() {
            return Ok(None);
        }
        let candidates: Vec<(i64, String, String, String)> = {
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT id, eagle_id, name, ext FROM items
                     WHERE id > ?1 AND phash IS NULL AND trashed_at_ms IS NULL
                       AND kind IN {HASHABLE_KINDS_SQL}
                     ORDER BY id LIMIT ?2"
                ))
                .map_err(storage_err)?;
            stmt.query_map(params![after, batch as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(storage_err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(storage_err)?
        };
        let Some(last_id) = candidates.last().map(|c| c.0) else {
            return Ok(None);
        };
        let todo: Vec<&(i64, String, String, String)> = {
            let failed = self.phash_failed.lock().unwrap_or_else(|e| e.into_inner());
            candidates
                .iter()
                .filter(|c| !failed.contains(&c.0))
                .collect()
        };
        let results: Vec<(i64, Option<u64>)> = decode_pool().install(|| {
            todo.par_iter()
                .map(|(id, eagle_id, name, ext)| {
                    let hash = self
                        .resolve_thumb_on_disk(eagle_id, name, ext)
                        .and_then(|path| phoenix_media::ingest::item_phash_file(&path));
                    (*id, hash)
                })
                .collect()
        });
        let mut hashes = Vec::with_capacity(results.len());
        {
            let mut failed = self.phash_failed.lock().unwrap_or_else(|e| e.into_inner());
            for (id, hash) in results {
                match hash {
                    Some(hash) => hashes.push((id, hash)),
                    None => {
                        failed.insert(id);
                    }
                }
            }
        }
        let hashed = if hashes.is_empty() {
            0
        } else {
            if wait_catalog_before_commit {
                self.wait_while_catalog_builds();
            }
            self.write_phashes(&hashes)?
        };
        Ok(Some(PhashStep {
            scanned: candidates.len(),
            decoded: todo.len(),
            hashed,
            last_id,
        }))
    }

    /// Writes `(id, phash)` pairs for rows that still have no hash, as one bookkeeping commit.
    fn write_phashes(&self, hashes: &[(i64, u64)]) -> Result<usize> {
        if self.is_read_only() {
            return Ok(0);
        }
        let mut db = self.lock_writer_ready()?;
        if self.is_read_only() {
            return Ok(0);
        }
        Self::with_backfill_pragmas(&mut db, |db| {
            let (written, _) = self.run_bookkeeping_tx(db, |tx| {
                let mut written = 0usize;
                let mut update = tx
                    .prepare_cached("UPDATE items SET phash = ?1 WHERE id = ?2 AND phash IS NULL")
                    .map_err(storage_err)?;
                for (id, hash) in hashes {
                    // Stored as SQLite's signed INTEGER, bit for bit (as `phoenix_db::items` does).
                    written += update
                        .execute(params![*hash as i64, id])
                        .map_err(storage_err)?;
                }
                Ok((written > 0, written))
            })?;
            Ok(written)
        })
    }

    /// Hashes the library's unhashed images in the background, unless a run is already going.
    /// Called when a library is attached and again when Similar mode finds unhashed images
    /// (items synced or imported without a hash since the last run). Holds the library weakly,
    /// so a library switch (the old library dropped) ends the run at the next step.
    pub fn spawn_phash_backfill(lib: &Arc<Self>) {
        Self::spawn_phash_backfill_notifying(lib, || {});
    }

    /// Same as [`Self::spawn_phash_backfill`], invoking `on_done` when the run finishes after
    /// writing at least one new perceptual hash so an open Similar-mode view can refresh.
    pub fn spawn_phash_backfill_notifying(
        lib: &Arc<Self>,
        on_done: impl FnOnce() + Send + 'static,
    ) {
        if lib.is_read_only() {
            return;
        }
        if lib
            .phash_backfill_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let weak = Arc::downgrade(lib);
        let spawned = std::thread::Builder::new()
            .name("suzaku-phash-backfill".into())
            .spawn(move || {
                let written = Self::run_phash_backfill(&weak, true);
                if let Some(lib) = weak.upgrade() {
                    lib.phash_backfill_running.store(false, Ordering::Release);
                }
                if written > 0 {
                    on_done();
                }
            });
        if spawned.is_err() {
            lib.phash_backfill_running.store(false, Ordering::Release);
        }
    }

    /// The backfill loop: one step at a time until no candidate is left (or the library is
    /// gone), pausing between steps (`idle`) and waiting while the catalog is being built (a
    /// build finished across a backfill commit would be stale on arrival). Transient lock
    /// failures (the daemon writing) are retried with a growing pause; other errors end the run.
    /// Returns the total number of new hashes written.
    pub(crate) fn run_phash_backfill(lib: &Weak<Self>, idle: bool) -> usize {
        let Some(first_lib) = lib.upgrade() else {
            return 0;
        };
        if first_lib.is_read_only() {
            return 0;
        }
        let Ok(read_conn) = open_read_only(&first_lib.db_path) else {
            return 0;
        };
        let checkpointer = rusqlite::Connection::open(&first_lib.db_path)
            .ok()
            .inspect(|conn| {
                let _ = conn.busy_timeout(Duration::from_millis(250));
            });
        drop(first_lib);

        let mut after = 0i64;
        let mut failures = 0u32;
        let mut batches_written = 0usize;
        let mut total_written = 0usize;
        loop {
            let Some(lib) = lib.upgrade() else {
                return total_written;
            };
            if lib.is_read_only() {
                return total_written;
            }
            lib.wait_while_catalog_builds();
            if idle && crate::assets::is_thumbnail_decode_busy() {
                drop(lib);
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            let started = std::time::Instant::now();
            match lib.backfill_phash_step_on(&read_conn, after, PHASH_BACKFILL_BATCH, idle) {
                Ok(Some(step)) => {
                    failures = 0;
                    after = step.last_id;
                    total_written += step.hashed;
                    if step.hashed > 0 {
                        batches_written += 1;
                        if batches_written.is_multiple_of(PHASH_BACKFILL_CHECKPOINT_EVERY)
                            && let Some(conn) = &checkpointer
                        {
                            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
                        }
                    }
                }
                Ok(None) => {
                    if batches_written > 0
                        && let Some(conn) = &checkpointer
                    {
                        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
                    }
                    return total_written;
                }
                Err(e)
                    if is_transient_sqlite_error(&e) && failures < PALETTE_BACKFILL_MAX_RETRIES =>
                {
                    failures += 1;
                    drop(lib);
                    let wait = PALETTE_BACKFILL_RETRY_BASE * 2u32.saturating_pow(failures.min(7));
                    std::thread::sleep(wait.min(PALETTE_BACKFILL_RETRY_MAX));
                    continue;
                }
                Err(error) => {
                    eprintln!("suzaku: pHash backfill stopped: {error}");
                    return total_written;
                }
            }
            drop(lib);
            if idle {
                std::thread::sleep((started.elapsed() * 2).max(PHASH_BACKFILL_PAUSE));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::seeded_library;

    fn write_png(path: &std::path::Path, seed: u32) {
        let image = image::RgbImage::from_fn(96, 64, |x, y| {
            let v = (x * (3 + seed) + y * (5 + 2 * seed) + (x * y * seed) % 37) % 256;
            image::Rgb([v as u8, (255 - v) as u8, ((x + seed * 40) % 256) as u8])
        });
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        image.save(path).unwrap();
    }

    fn phash_of(lib: &LiveLibrary, id: i64) -> Option<i64> {
        lib.aux()
            .conn()
            .query_row("SELECT phash FROM items WHERE id = ?1", [id], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn backfill_hashes_images_from_thumbnails_skips_the_rest_and_resumes() {
        let (lib, dir) = seeded_library("phash-backfill");
        let images = lib.library_root.clone().unwrap().join("images");
        // Items 1 and 3 have thumbnails; 2 has an undecodable one; 4 has none at all. Item 6
        // is a video and 7 a GIF without files; 5 is a PDF.
        write_png(&images.join("EAGLE00000001.info/item1_thumbnail.png"), 1);
        write_png(&images.join("EAGLE00000003.info/item3_thumbnail.png"), 3);
        let broken = images.join("EAGLE00000002.info/item2_thumbnail.png");
        std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
        std::fs::write(&broken, b"not a png").unwrap();
        assert_eq!(lib.count_unhashed_images(), 5, "items 1-4 and the GIF");

        // A batch of two: ids 1 and 2 (2 is given up on for the session, not retried).
        let step = lib.backfill_phash_step(0, 2).unwrap().expect("candidates");
        assert_eq!(
            step,
            PhashStep {
                scanned: 2,
                decoded: 2,
                hashed: 1,
                last_id: 2
            }
        );
        let expected = phoenix_media::ingest::item_phash_file(
            &images.join("EAGLE00000001.info/item1_thumbnail.png"),
        )
        .unwrap();
        assert_eq!(phash_of(&lib, 1), Some(expected as i64));
        assert_eq!(phash_of(&lib, 2), None);
        assert!(lib.phash_failed_for_test(2));
        assert_eq!(
            lib.count_unhashed_images(),
            3,
            "item 2 no longer counts as pending"
        );
        // Rescanning from the start skips the given-up item instead of decoding it again.
        let again = lib.backfill_phash_step(0, 2).unwrap().expect("candidates");
        assert_eq!((again.scanned, again.decoded, again.hashed), (2, 1, 1));
        assert_eq!(
            again.last_id, 3,
            "item 1 is hashed, so 2 and 3 are the candidates"
        );

        // The run loop finishes the rest and stops; the video, the PDF and the trashed item are
        // never candidates.
        lib.batch_move_to_trash(&[phoenix_core::ItemId(4)], 5)
            .unwrap();
        let lib = Arc::new(lib);
        LiveLibrary::run_phash_backfill(&Arc::downgrade(&lib), false);
        assert!(phash_of(&lib, 3).is_some());
        assert_eq!(
            phash_of(&lib, 2),
            None,
            "undecodable thumbnail stays unhashed"
        );
        assert_eq!(phash_of(&lib, 4), None, "trashed items are skipped");
        assert_eq!(phash_of(&lib, 6), None, "videos are never hashed");
        // Resumable: a fresh run only looks at what is still NULL and changes nothing hashed.
        let before = phash_of(&lib, 1);
        LiveLibrary::run_phash_backfill(&Arc::downgrade(&lib), false);
        assert_eq!(phash_of(&lib, 1), before);
        assert_eq!(
            lib.count_unhashed_images(),
            0,
            "item 2 and the file-less GIF were given up on, so nothing is left pending"
        );
        assert!(lib.phash_failed_for_test(7));
        assert!(lib.backfill_phash_step(7, 32).unwrap().is_none());
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn backfill_stops_once_the_library_is_dropped() {
        let (lib, dir) = seeded_library("phash-backfill-drop");
        let lib = Arc::new(lib);
        let weak = Arc::downgrade(&lib);
        drop(lib);
        // Returns immediately instead of touching a closed library.
        LiveLibrary::run_phash_backfill(&weak, true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn backfill_commits_keep_the_warm_catalog() {
        let (lib, dir) = seeded_library("phash-backfill-catalog");
        let images = lib.library_root.clone().unwrap().join("images");
        write_png(&images.join("EAGLE00000001.info/item1_thumbnail.png"), 1);
        crate::library::tests::install_catalog(&lib);
        assert!(lib.catalog_is_fresh(), "catalog warmed");
        assert_eq!(lib.backfill_phash_step(0, 8).unwrap().unwrap().hashed, 1);
        assert!(
            lib.catalog_is_fresh(),
            "the bookkeeping commit restamped the catalog instead of dropping it"
        );
        assert_eq!(
            lib.foreign_commit_triggers.load(Ordering::Relaxed),
            0,
            "pHash backfill commit must never trigger on_foreign_commit"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn backfill_phash_step_never_locks_aux_conn() {
        let (lib, dir) = seeded_library("phash-no-aux-lock");
        let images = lib.library_root.clone().unwrap().join("images");
        write_png(&images.join("EAGLE00000001.info/item1_thumbnail.png"), 1);
        let lib = Arc::new(lib);

        let _aux_guard = lib.aux_conn.lock().unwrap();
        let worker_lib = Arc::clone(&lib);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let step = worker_lib.backfill_phash_step(0, 8);
            let _ = tx.send(step);
        });
        let step = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("backfill_phash_step must never deadlock on aux_conn")
            .expect("step ok")
            .expect("candidate");
        assert_eq!(step.hashed, 1);
        handle.join().unwrap();
        drop(_aux_guard);
        let _ = std::fs::remove_dir_all(dir);
    }
}
