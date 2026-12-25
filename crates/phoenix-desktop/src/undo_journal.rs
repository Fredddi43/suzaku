//! The on-disk copy of the desktop's Undo / Redo stacks (`desktop_undo_journal`, schema v17).
//!
//! [`crate::undo::UndoStack`] sends every change of its stacks here as a [`JournalOp`]; one
//! writer thread per open library applies them in order, as bookkeeping commits on the
//! library's writer connection (they leave the warm catalog valid), so a busy database never
//! stalls the UI thread. [`load`] reads the stacks back when a library opens (on the
//! library-open worker, through the bootstrap). The journal lives in the library's own
//! database, so every library keeps its own history.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, params};

use crate::library::LiveLibrary;
use crate::undo::{UNDO_CAP, UndoEntry};

/// The shape of `undo_json` / `redo_json` / `check_json` this build writes and reads (2: per-item
/// checks in `check_json`). A row of any other format is dropped when the history is loaded.
pub const JOURNAL_FORMAT: i64 = 2;

/// Attempts per batch of operations before the batch is given up (and logged).
const ATTEMPTS: usize = 4;
/// How long dropping a journal waits for its queued writes (app exit, library switch).
const DRAIN_WAIT: Duration = Duration::from_secs(2);

/// Which stack a row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stack {
    Undo,
    Redo,
}

impl Stack {
    fn as_str(self) -> &'static str {
        match self {
            Stack::Undo => "undo",
            Stack::Redo => "redo",
        }
    }
}

/// One change of the stacks, applied in order.
#[derive(Debug)]
pub enum JournalOp {
    /// Writes `entry` (by its id) on `stack` at `pos`, replacing an existing row of the id.
    Put {
        stack: Stack,
        pos: i64,
        entry: Box<UndoEntry>,
    },
    /// Removes the rows of these ids.
    Delete(Vec<u64>),
    /// Removes every row.
    Clear,
    /// Answers once everything sent before it is written.
    Flush(Sender<()>),
}

/// The stacks read back from a library's journal.
#[derive(Debug, Default)]
pub struct LoadedJournal {
    /// Oldest first; the last one is the next Undo.
    pub undo: Vec<UndoEntry>,
    /// Oldest first; the last one is the next Redo.
    pub redo: Vec<UndoEntry>,
    /// The next unused row id and position.
    pub next_id: u64,
    pub next_pos: i64,
    /// Rows that were not loaded (unknown format, unreadable, past the cap, or below such a
    /// row): the stack deletes them through its journal.
    pub dropped: Vec<u64>,
}

/// Reads the journal of the library open on `conn`. An unreadable table reads as empty.
pub fn load(conn: &Connection) -> LoadedJournal {
    let mut out = LoadedJournal::default();
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, stack, pos, label, undo_json, redo_json, format, check_json
         FROM desktop_undo_journal ORDER BY pos ASC, id ASC",
    ) else {
        return out;
    };
    type Row = (i64, String, i64, String, String, String, i64, String);
    let rows: Vec<Row> = match stmt.query_map([], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
            r.get(7)?,
        ))
    }) {
        Ok(rows) => rows.flatten().collect(),
        Err(_) => return out,
    };
    // `None` marks a row that could not be read: every step below it on its stack would run
    // against state that step left behind, so it goes too.
    let mut undo: Vec<(u64, Option<UndoEntry>)> = Vec::new();
    let mut redo: Vec<(u64, Option<UndoEntry>)> = Vec::new();
    for (id, stack, pos, label, undo_json, redo_json, format, check_json) in rows {
        let id = u64::try_from(id).unwrap_or(0);
        out.next_id = out.next_id.max(id);
        out.next_pos = out.next_pos.max(pos.saturating_add(1));
        let entry = (format == JOURNAL_FORMAT)
            .then(|| {
                Some(UndoEntry {
                    label,
                    undo: serde_json::from_str(&undo_json).ok()?,
                    redo: serde_json::from_str(&redo_json).ok()?,
                    check: serde_json::from_str(&check_json).ok()?,
                    id,
                })
            })
            .flatten();
        match stack.as_str() {
            "undo" => undo.push((id, entry)),
            "redo" => redo.push((id, entry)),
            _ => out.dropped.push(id),
        }
    }
    out.undo = keep_readable_top(undo, &mut out.dropped);
    out.redo = keep_readable_top(redo, &mut out.dropped);
    out
}

/// The readable steps above the topmost unreadable one, at most [`UNDO_CAP`] of them; the ids
/// of everything else go to `dropped`.
fn keep_readable_top(
    rows: Vec<(u64, Option<UndoEntry>)>,
    dropped: &mut Vec<u64>,
) -> Vec<UndoEntry> {
    let cut = rows
        .iter()
        .rposition(|(_, entry)| entry.is_none())
        .map_or(0, |i| i + 1);
    let cut = cut.max(rows.len().saturating_sub(UNDO_CAP));
    let mut kept = Vec::with_capacity(rows.len() - cut);
    for (i, (id, entry)) in rows.into_iter().enumerate() {
        match entry {
            Some(entry) if i >= cut => kept.push(entry),
            _ => dropped.push(id),
        }
    }
    kept
}

/// The writer of one library's journal: a thread that applies [`JournalOp`]s in order.
#[derive(Debug)]
pub struct Journal {
    tx: Mutex<Option<Sender<JournalOp>>>,
    done: Mutex<Option<Receiver<()>>>,
}

impl Journal {
    /// Starts the writer of `lib`'s journal.
    pub fn open(lib: Arc<LiveLibrary>) -> Self {
        let (tx, rx) = mpsc::channel::<JournalOp>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("undo-journal".into())
            .spawn(move || {
                writer_loop(&lib, &rx);
                let _ = done_tx.send(());
            });
        let tx = spawned.is_ok().then_some(tx);
        Self {
            tx: Mutex::new(tx),
            done: Mutex::new(Some(done_rx)),
        }
    }

    /// Queues `op`; never blocks.
    pub fn send(&self, op: JournalOp) {
        if let Some(tx) = self
            .tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            let _ = tx.send(op);
        }
    }

    /// Waits (at most `wait`) until everything queued so far is written. `true` when it was.
    pub fn flush(&self, wait: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        self.send(JournalOp::Flush(tx));
        rx.recv_timeout(wait).is_ok()
    }
}

impl Drop for Journal {
    /// Lets the writer finish what is queued (bounded: an app that quits right after an edit
    /// keeps it, a wedged database never holds the quit up for long).
    fn drop(&mut self) {
        self.tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(done) = self
            .done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = done.recv_timeout(DRAIN_WAIT);
        }
    }
}

/// A queued [`JournalOp`] with its JSON already made (outside the writer lock).
enum Prepared {
    Put {
        id: i64,
        stack: Stack,
        pos: i64,
        label: String,
        undo: String,
        redo: String,
        check: String,
    },
    Delete(Vec<i64>),
    Clear,
}

fn prepare(op: JournalOp, replies: &mut Vec<Sender<()>>) -> Option<Prepared> {
    let id = |id: u64| i64::try_from(id).unwrap_or(i64::MAX);
    match op {
        JournalOp::Put { stack, pos, entry } => {
            let json = serde_json::to_string(&entry.undo).and_then(|undo| {
                Ok((
                    undo,
                    serde_json::to_string(&entry.redo)?,
                    serde_json::to_string(&entry.check)?,
                ))
            });
            match json {
                Ok((undo, redo, check)) => Some(Prepared::Put {
                    id: id(entry.id),
                    stack,
                    pos,
                    undo,
                    redo,
                    check,
                    label: entry.label,
                }),
                Err(e) => {
                    // Not expected (every `Edit` serialises); the step stays in memory but is
                    // missing after a restart.
                    eprintln!(
                        "suzaku: could not save undo step “{}” to the library: {e}",
                        entry.label
                    );
                    None
                }
            }
        }
        JournalOp::Delete(ids) => Some(Prepared::Delete(ids.into_iter().map(id).collect())),
        JournalOp::Clear => Some(Prepared::Clear),
        JournalOp::Flush(reply) => {
            replies.push(reply);
            None
        }
    }
}

fn writer_loop(lib: &LiveLibrary, rx: &Receiver<JournalOp>) {
    while let Ok(first) = rx.recv() {
        // Everything already queued goes into the same transaction.
        let mut replies = Vec::new();
        let mut ops: Vec<Prepared> = prepare(first, &mut replies).into_iter().collect();
        while let Ok(more) = rx.try_recv() {
            ops.extend(prepare(more, &mut replies));
        }
        if !ops.is_empty() {
            let mut written = false;
            for attempt in 0..ATTEMPTS {
                // The writer connection waits out another process's lock itself (and gives up
                // after its patience): retry a few times before giving up on this batch.
                if lib.bookkeeping_write(|tx| apply(tx, &ops)).is_ok() {
                    written = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(250 * (attempt as u64 + 1)));
            }
            if !written {
                eprintln!(
                    "suzaku: could not save {} undo history change(s) to the library; \
                     the history may be out of date after a restart",
                    ops.len()
                );
            }
        }
        for reply in replies {
            let _ = reply.send(());
        }
    }
}

fn apply(tx: &rusqlite::Transaction<'_>, ops: &[Prepared]) -> rusqlite::Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    for op in ops {
        match op {
            Prepared::Put {
                id,
                stack,
                pos,
                label,
                undo,
                redo,
                check,
            } => {
                tx.execute(
                    "INSERT INTO desktop_undo_journal
                         (id, stack, pos, label, undo_json, redo_json, format, created_at_ms,
                          check_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(id) DO UPDATE SET stack = excluded.stack, pos = excluded.pos,
                         label = excluded.label, undo_json = excluded.undo_json,
                         redo_json = excluded.redo_json, format = excluded.format,
                         check_json = excluded.check_json",
                    params![
                        id,
                        stack.as_str(),
                        pos,
                        label,
                        undo,
                        redo,
                        JOURNAL_FORMAT,
                        now,
                        check
                    ],
                )?;
            }
            Prepared::Delete(ids) => {
                let mut stmt =
                    tx.prepare_cached("DELETE FROM desktop_undo_journal WHERE id = ?1")?;
                for id in ids {
                    stmt.execute([id])?;
                }
            }
            Prepared::Clear => {
                tx.execute("DELETE FROM desktop_undo_journal", [])?;
            }
        }
    }
    Ok(())
}

/// How many rows the journal of the database at `conn` holds (tests and diagnostics).
#[cfg(test)]
pub fn row_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM desktop_undo_journal", [], |r| {
        r.get(0)
    })
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::undo::{Edit, UndoStack};
    use phoenix_core::ItemId;

    fn temp_db(name: &str) -> (std::path::PathBuf, Arc<LiveLibrary>) {
        let (lib, dir) = crate::library::tests::seeded_library(&format!("journal-{name}"));
        (dir, Arc::new(lib))
    }

    fn reopen_conn(lib: &LiveLibrary) -> Connection {
        Connection::open(&lib.db_path).unwrap()
    }

    fn rating(n: u32) -> UndoEntry {
        UndoEntry::new(
            format!("edit {n}"),
            Edit::Rating(vec![(ItemId(n), 0)]),
            Edit::Rating(vec![(ItemId(n), 5)]),
        )
    }

    fn reopen(lib: &LiveLibrary) -> LoadedJournal {
        load(&reopen_conn(lib))
    }

    #[test]
    fn the_stacks_survive_a_reopen_in_order() {
        let (dir, lib) = temp_db("reopen");
        {
            let journal = Arc::new(Journal::open(lib.clone()));
            let mut stack = UndoStack::with_journal(journal.clone(), LoadedJournal::default());
            for n in 1..=3 {
                stack.record(rating(n));
            }
            let three = stack.take_undo().unwrap();
            stack.finish_undo(three);
            assert!(journal.flush(Duration::from_secs(10)));
        }
        let loaded = reopen(&lib);
        let labels = |v: &[UndoEntry]| v.iter().map(|e| e.label.clone()).collect::<Vec<String>>();
        assert_eq!(labels(&loaded.undo), ["edit 1", "edit 2"]);
        assert_eq!(labels(&loaded.redo), ["edit 3"]);
        assert!(loaded.dropped.is_empty());
        // The reloaded stack keeps numbering after the stored rows and keeps working.
        let journal = Arc::new(Journal::open(lib.clone()));
        let mut stack = UndoStack::with_journal(journal.clone(), loaded);
        let redo = stack
            .take_redo()
            .expect("edit 3 is redoable after the restart");
        assert_eq!(redo.redo, Edit::Rating(vec![(ItemId(3), 5)]));
        stack.finish_redo(redo);
        stack.record(rating(4));
        assert!(journal.flush(Duration::from_secs(10)));
        drop(stack);
        drop(journal);
        let loaded = reopen(&lib);
        assert_eq!(
            labels(&loaded.undo),
            ["edit 1", "edit 2", "edit 3", "edit 4"]
        );
        assert!(loaded.redo.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_journal_is_capped_and_prunes_the_oldest_steps() {
        let (dir, lib) = temp_db("cap");
        {
            let journal = Arc::new(Journal::open(lib.clone()));
            let mut stack = UndoStack::with_journal(journal.clone(), LoadedJournal::default());
            for n in 0..(UNDO_CAP as u32 + 30) {
                stack.record(rating(n));
            }
            assert!(journal.flush(Duration::from_secs(10)));
            let conn = reopen_conn(&lib);
            assert_eq!(
                row_count(&conn),
                UNDO_CAP as i64,
                "pruned rows leave the table"
            );
        }
        let loaded = reopen(&lib);
        assert_eq!(loaded.undo.len(), UNDO_CAP);
        assert_eq!(
            loaded.undo[0].label, "edit 30",
            "the oldest 30 were dropped"
        );
        // Rows past the cap (a journal written by hand, or by a build with a bigger cap) are
        // dropped at load and deleted through the journal.
        let conn = reopen_conn(&lib);
        for n in 0..5 {
            conn.execute(
                "INSERT INTO desktop_undo_journal (stack, pos, label, undo_json, redo_json, format)
                 VALUES ('undo', ?1, 'old', '{\"Trash\":[]}', '{\"Restore\":[]}', ?2)",
                [-100 + n, JOURNAL_FORMAT],
            )
            .unwrap();
        }
        let loaded = reopen(&lib);
        assert_eq!(loaded.undo.len(), UNDO_CAP);
        assert_eq!(loaded.dropped.len(), 5);
        let journal = Arc::new(Journal::open(lib.clone()));
        let stack = UndoStack::with_journal(journal.clone(), loaded);
        assert!(journal.flush(Duration::from_secs(10)));
        assert_eq!(row_count(&conn), UNDO_CAP as i64);
        drop(stack);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unreadable_row_drops_itself_and_every_step_below_it() {
        let (dir, lib) = temp_db("unreadable");
        {
            let journal = Arc::new(Journal::open(lib.clone()));
            let mut stack = UndoStack::with_journal(journal.clone(), LoadedJournal::default());
            for n in 1..=4 {
                stack.record(rating(n));
            }
            assert!(journal.flush(Duration::from_secs(10)));
        }
        let conn = reopen_conn(&lib);
        conn.execute(
            "UPDATE desktop_undo_journal SET undo_json = 'not json' WHERE label = 'edit 2'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE desktop_undo_journal SET format = 99 WHERE label = 'edit 4'",
            [],
        )
        .unwrap();
        let loaded = reopen(&lib);
        assert!(
            loaded.undo.is_empty(),
            "edit 4 is unknown: nothing below it can run"
        );
        assert_eq!(loaded.dropped.len(), 4);
        conn.execute(
            "UPDATE desktop_undo_journal SET format = ?1 WHERE label = 'edit 4'",
            [JOURNAL_FORMAT],
        )
        .unwrap();
        let loaded = reopen(&lib);
        let labels: Vec<_> = loaded.undo.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["edit 3", "edit 4"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clear_discard_and_folding_are_mirrored() {
        let (dir, lib) = temp_db("mirror");
        let journal = Arc::new(Journal::open(lib.clone()));
        let mut stack = UndoStack::with_journal(journal.clone(), LoadedJournal::default());
        stack.record(rating(1));
        let (recorded, cleared) = (stack.recorded_count(), stack.clear_count());
        stack.record(rating(2));
        stack.record(rating(3));
        let folded = stack.take_recorded_since(recorded, cleared).unwrap();
        assert_eq!(folded.len(), 2);
        stack.record(UndoEntry::new(
            "folded",
            Edit::Many(vec![]),
            Edit::Many(vec![]),
        ));
        let top = stack.take_undo().unwrap();
        stack.discard(top);
        assert!(journal.flush(Duration::from_secs(10)));
        let loaded = reopen(&lib);
        let labels: Vec<_> = loaded.undo.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["edit 1"]);
        stack.clear();
        assert!(journal.flush(Duration::from_secs(10)));
        assert!(reopen(&lib).undo.is_empty());
        // A clone of the state never writes the journal.
        let mut copy = stack.clone();
        copy.record(rating(9));
        assert!(journal.flush(Duration::from_secs(10)));
        assert!(reopen(&lib).undo.is_empty());
        drop(stack);
        drop(journal);
        let _ = std::fs::remove_dir_all(dir);
    }
}
