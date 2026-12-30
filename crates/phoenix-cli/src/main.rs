//! Suzaku CLI for library storage, sync, export, queries, deduplication and pairing.
//!
//! Global flags: `--db <path>` (local SQLite library), `--daemon-url <url>` (live daemon),
//! `--json` (machine-readable output). With `--daemon-url`, `status` reads the daemon's
//! `/health` endpoint. Otherwise it reads the specified local database.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use phoenix_core::{FolderId, Item, ItemId, ParsedQuery, PhoenixError, Result, Tag, TagId, now_ms};
use phoenix_db::PhoenixDb;
use phoenix_db::folders::FolderRepository;
use phoenix_db::items::{ItemRepository, write_adopted_eagle_items};
use phoenix_db::tags::TagRepository;
use phoenix_eagle::EagleItemMetadata;
use phoenix_eagle::parser::{parse_item_metadata_bytes, to_phoenix_item};
use phoenix_eagle::root_meta::{
    FlattenedEagleRoot, flatten_root_metadata, parse_root_metadata_file,
};
use phoenix_eagle::{DefaultEagleExporter, EagleExporter, EagleScanner, ExportMode};
use phoenix_index::LibraryIndex;
use phoenix_media::hash::{MihIndex, cluster_near_duplicates};
use phoenix_remote::pairing::{
    DEFAULT_TTL_MS, PairingManager, encode_pairing_qr_payload, encode_pairing_uri,
};
use serde_json::{Value, json};

#[derive(Debug, Parser)]
#[command(
    name = "suzaku-cli",
    version,
    about = "Manage Suzaku libraries, preview sync changes and query items"
)]
struct Cli {
    /// Path to the Suzaku SQLite library database.
    #[arg(long)]
    db: Option<PathBuf>,
    /// Daemon base URL for `status` (for example, http://127.0.0.1:47120).
    #[arg(long)]
    daemon_url: Option<String>,
    /// Emit machine-readable JSON instead of human text.
    #[arg(long, global = true)]
    json: bool,
    /// Include items, folders, and tags inside password-protected folders (excluded by default).
    #[arg(long, global = true)]
    include_locked: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum StorageAction {
    /// Show the layout, the disk the library is on and the snapshot.
    Status,
    /// Move the library's data into `<library>/suzaku/` now (the desktop and daemon do this at
    /// launch). `--db-local` keeps the database where it is, `--db-in-library` moves it too; the
    /// default keeps it local unless Suzaku detects an internal solid-state drive.
    Migrate {
        #[arg(long, conflicts_with = "db_in_library")]
        db_local: bool,
        #[arg(long)]
        db_in_library: bool,
    },
    /// Move the live database: into a directory on a local disk, or back into the library.
    SetDbLocation {
        /// A local directory for the database (the rest stays in `<library>/suzaku/`).
        #[arg(long, conflicts_with = "in_library")]
        dir: Option<PathBuf>,
        #[arg(long)]
        in_library: bool,
    },
    /// Write the consistent database copy `<library>/suzaku/suzaku.snapshot.db` now.
    Snapshot,
    /// Make the snapshot active on this computer. Quit the previous server
    /// and desktop first. Pass the missing <library>/suzaku/suzaku.db as --db.
    RestoreSnapshot,
    /// Create, list, or restore versioned SQLite library backups.
    Backup {
        #[command(subcommand)]
        action: BackupAction,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BackupReasonCli {
    Manual,
    Scheduled,
    #[value(name = "pre-ai", alias = "pre_ai")]
    PreAi,
}

impl BackupReasonCli {
    fn to_reason(self) -> phoenix_db::layout::BackupReason {
        match self {
            Self::Manual => phoenix_db::layout::BackupReason::Manual,
            Self::Scheduled => phoenix_db::layout::BackupReason::Scheduled,
            Self::PreAi => phoenix_db::layout::BackupReason::PreAi,
        }
    }
}

#[derive(Debug, Subcommand)]
enum BackupAction {
    /// Create a verified versioned SQLite backup now.
    Create {
        /// Destination folder for backups (defaults to `<app_data_dir>/backups/<library-slug>`).
        #[arg(long)]
        dest: Option<PathBuf>,
        /// Trigger reason recorded in the backup metadata.
        #[arg(long, value_enum, default_value_t = BackupReasonCli::Manual)]
        reason: BackupReasonCli,
        /// Retain at most this many recent backups after verified creation.
        #[arg(long)]
        keep: Option<usize>,
    },
    /// List versioned backups saved for this library.
    List {
        /// Backup folder to inspect (defaults to `<app_data_dir>/backups/<library-slug>`).
        #[arg(long)]
        dest: Option<PathBuf>,
    },
    /// Verify a backup, save a Pre-Restore safety copy of the live database, and restore it.
    Restore {
        /// Path to the `.db` backup file to restore.
        snapshot: PathBuf,
        /// Folder where the Pre-Restore safety copy is stored (defaults to the snapshot's folder or default backup dir).
        #[arg(long)]
        dest: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Adopt an existing Eagle `.library` folder in place (non-destructive).
    Adopt {
        path: PathBuf,
        /// Optional Eagle NDJSON library cache file (e.g. `%APPDATA%/Eagle/library-caches/<hash>.txt`)
        /// for fast read-only streaming import of 1M+ item libraries without walking a USB HDD.
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Make this a Suzaku-managed library: create `<library>/suzaku/` with its manifest, and
        /// remember where this machine keeps the database when it is not inside that folder.
        /// (The desktop passes it; scripts that only read a library leave it off.)
        #[arg(long)]
        link: bool,
    },
    /// Export to a separate destination in Eagle format. In-place mode rewrites
    /// destination metadata. For the adopted library, use `sync-to-eagle --dry-run`.
    Export {
        dest: PathBuf,
        #[arg(long, value_enum, default_value_t = ExportCliMode::InPlace)]
        mode: ExportCliMode,
        /// Eagle library the items were adopted from. It supplies the asset files for
        /// `--mode copy|hardlink`; when omitted those modes export metadata only.
        /// In-place exports default it to `dest`.
        #[arg(long)]
        source: Option<PathBuf>,
    },
    /// Write changes to the adopted Eagle library. Close Eagle first. Use `--dry-run`
    /// to preview the changes. Backups are stored in `<library>/suzaku/eagle-sync/backups/`.
    SyncToEagle {
        /// Count what would change; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Compare every item with Eagle's file instead of only the changed ones (slow on a
        /// USB disk: one file read per item).
        #[arg(long)]
        full: bool,
        /// Allow unimported changes, including folder and tag group merges.
        /// Conflicting item edits and deletions are still skipped.
        #[arg(long)]
        allow_eagle_newer: bool,
        /// Also replace conflicting items and send conflicting deletions to Trash.
        /// Review this option with --dry-run first.
        #[arg(long, requires = "allow_eagle_newer")]
        overwrite_conflicts: bool,
        /// Afterwards keep only this many backup sets (the newest).
        #[arg(long)]
        keep_backups: Option<usize>,
    },
    /// Where this library's data lives (`<library>/suzaku/`), the database location and the
    /// portable snapshot.
    Storage {
        #[command(subcommand)]
        action: StorageAction,
    },
    /// Check originals without changing media or catalog records. Requires writable
    /// lock files (.open.lock) and SQLite sidecars beside the database.
    Audit {
        /// Maximum issues to print. Counts always cover all active items.
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Show daemon or local library status.
    Status,
    /// Query items using the Suzaku query DSL (tag:, ext:, kind:, rating:, …).
    Query {
        #[arg(allow_hyphen_values = true)]
        expr: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Find exact (BLAKE3) and perceptual near-duplicates.
    Dedupe {
        #[arg(long, default_value_t = 4)]
        max_hamming: u32,
    },
    /// Mint a short-lived QR / QuickConnect pairing ticket.
    ///
    /// The ticket is minted locally (offline): its single-use challenge lives only in
    /// this process's pairing manager, so no running daemon can redeem it unless the
    /// ticket is handed over (see `--persist`) or the daemon mints its own.
    Pair {
        /// Node id the ticket advertises as the pairing daemon.
        #[arg(long, default_value = "suzaku-cli")]
        node_id: String,
        /// Persist the full ticket (including its single-use challenge) to this JSON path
        /// for hand-off to a daemon or test harness.
        #[arg(long)]
        persist: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ExportCliMode {
    InPlace,
    Hardlink,
    Copy,
}

impl ExportCliMode {
    fn to_eagle(self) -> ExportMode {
        match self {
            ExportCliMode::InPlace => ExportMode::InPlaceWithBackup,
            ExportCliMode::Hardlink => ExportMode::NewFolderHardlink,
            ExportCliMode::Copy => ExportMode::NewFolderCopy,
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let (human, machine) = dispatch(&cli).await?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&machine)?);
    } else {
        println!("{human}");
    }
    Ok(())
}

async fn dispatch(cli: &Cli) -> anyhow::Result<(String, Value)> {
    match &cli.command {
        Command::Adopt { path, cache, link } => {
            let db_path = require_db(&cli.db, "adopt")?;
            if *link {
                phoenix_db::layout::check_link_target(
                    db_path,
                    path,
                    phoenix_db::layout::user_dir().as_deref(),
                )?;
            }
            let summary = adopt_library(db_path, path, cache.as_deref())?;
            if *link {
                phoenix_db::layout::link_library(
                    db_path,
                    path,
                    phoenix_db::layout::user_dir().as_deref(),
                )?;
            }
            let machine = json!({
                "library": summary.library,
                "scanned_dirs": summary.scanned_dirs,
                "parsed_items": summary.parsed_items,
                "skipped_items": summary.skipped_items,
                "upserted_items": summary.upserted_items,
                "folders": summary.folders,
                "tags": summary.tags,
                "smart_folders": {
                    "added": summary.smart_folders.added,
                    "updated": summary.smart_folders.updated,
                    "skipped": summary.smart_folders.skipped,
                    "untranslated": summary.smart_folders.issues,
                },
                "db": db_path.display().to_string(),
            });
            let mut human = format!(
                "Adopted {}: {} dirs scanned, {} items parsed, {} skipped, {} upserted ({} folders, {} tags) into {}",
                summary.library,
                summary.scanned_dirs,
                summary.parsed_items,
                summary.skipped_items,
                summary.upserted_items,
                summary.folders,
                summary.tags,
                db_path.display()
            );
            human.push_str(&smart_folder_report(&summary.smart_folders));
            Ok((human, machine))
        }
        Command::Export { dest, mode, source } => {
            let db_path = require_db(&cli.db, "export")?;
            let machine = run_export(db_path, dest, mode.to_eagle(), source.as_deref())?;
            let human = format!(
                "Exported {} items / {} folders in {:?} mode to {} ({} entries written)",
                machine["items"],
                machine["folders"],
                mode,
                dest.display(),
                machine["written"]
            );
            Ok((human, machine))
        }
        Command::SyncToEagle {
            dry_run,
            full,
            allow_eagle_newer,
            overwrite_conflicts,
            keep_backups,
        } => {
            let db_path = require_db(&cli.db, "sync-to-eagle")?;
            run_sync_to_eagle(
                db_path,
                *dry_run,
                *full,
                *allow_eagle_newer,
                *overwrite_conflicts,
                *keep_backups,
            )
        }
        Command::Storage { action } => {
            let db_path = require_db(&cli.db, "storage")?;
            run_storage(db_path, action)
        }
        Command::Audit { limit } => {
            let layout = active_layout(require_db(&cli.db, "audit")?)?;
            run_audit(&layout, *limit)
        }
        Command::Status => {
            let (human, machine) = match (&cli.daemon_url, &cli.db) {
                (Some(url), _) => {
                    let machine = daemon_status(url).await?;
                    let human = format!(
                        "daemon {} {}: ok={}, epoch={}",
                        machine["service"], machine["version"], machine["ok"], machine["epoch"]
                    );
                    (human, machine)
                }
                (None, Some(db_path)) => {
                    let db_path = active_layout(db_path)?.db_path;
                    let machine = run_status_local_with_locked(&db_path, cli.include_locked)?;
                    let human = format!(
                        "library {}: {} items, {} folders, {} tags",
                        db_path.display(),
                        machine["items"],
                        machine["folders"],
                        machine["tags"]
                    );
                    (human, machine)
                }
                (None, None) => {
                    anyhow::bail!("status requires --daemon-url <url> or --db <path>");
                }
            };
            Ok((human, machine))
        }
        Command::Query { expr, limit } => {
            let db_path = require_db(&cli.db, "query")?;
            let machine = run_query_with_locked(
                &active_layout(db_path)?.db_path,
                expr,
                *limit,
                cli.include_locked,
            )?;
            let total = machine["total"].as_u64().unwrap_or(0);
            let shown = machine["items"].as_array().map(|a| a.len()).unwrap_or(0);
            let mut lines = vec![format!("{total} matches (showing {shown}):")];
            if let Some(items) = machine["items"].as_array() {
                for item in items {
                    lines.push(format!(
                        "  {:>6}  {}  ({}·{} bytes)",
                        item["id"], item["name"], item["ext"], item["size_bytes"]
                    ));
                }
            }
            Ok((lines.join("\n"), machine))
        }
        Command::Dedupe { max_hamming } => {
            let db_path = require_db(&cli.db, "dedupe")?;
            let machine = run_dedupe_with_locked(
                &active_layout(db_path)?.db_path,
                *max_hamming,
                cli.include_locked,
            )?;
            let exact = machine["exact_clusters"]
                .as_array()
                .map(|a| a.len())
                .unwrap_or(0);
            let near = machine["near_clusters"]
                .as_array()
                .map(|a| a.len())
                .unwrap_or(0);
            let mut lines = vec![format!(
                "{} items scanned: {} exact clusters, {} near clusters (max_hamming={max_hamming})",
                machine["items_scanned"], exact, near
            )];
            for (i, cluster) in machine["exact_clusters"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let names: Vec<String> = cluster["members"]
                    .as_array()
                    .map(|members| {
                        members
                            .iter()
                            .map(|m| {
                                m["name"].as_str().unwrap_or("?").to_string()
                                    + &format!(" (id {})", m["id"])
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                lines.push(format!("  exact #{}: {}", i + 1, names.join(", ")));
            }
            for (i, cluster) in machine["near_clusters"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let members: Vec<String> = cluster["members"]
                    .as_array()
                    .map(|members| {
                        members
                            .iter()
                            .map(|m| {
                                let name = m["name"].as_str().unwrap_or("?").to_string();
                                match m.get("distance") {
                                    Some(d) => format!("{name} (id {}, +{d} bits)", m["id"]),
                                    None => format!("{name} (id {})", m["id"]),
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                lines.push(format!("  near #{}: {}", i + 1, members.join(", ")));
            }
            Ok((lines.join("\n"), machine))
        }
        Command::Pair { node_id, persist } => {
            let machine = run_pair(node_id, persist.as_deref())?;
            let mut human = format!(
                "Pairing URI: {}\nQR payload: {}\nExpires at epoch ms: {}",
                machine["uri"], machine["qr_payload"], machine["expires_at_ms"]
            );
            human.push_str(
                "\nMinted locally (offline): the challenge exists only in this process, so a \
                 running daemon cannot redeem this ticket unless it is handed over with \
                 --persist (or the daemon mints its own).",
            );
            if let Some(path) = &persist {
                human.push_str(&format!("\nTicket JSON written to {}", path.display()));
            }
            Ok((human, machine))
        }
    }
}

/// The adopt output's Smart Folder lines: what was imported and every rule left behind.
fn smart_folder_report(import: &phoenix_eagle::smart_folders::SmartFolderImport) -> String {
    if import.added == 0 && import.updated == 0 && import.issues.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "\nEagle Smart Folders: {} added, {} updated, {} not imported",
        import.added, import.updated, import.skipped
    );
    if !import.issues.is_empty() {
        out.push_str(&format!(
            "\n{} rule(s) could not be translated:",
            import.issues.len()
        ));
        for issue in &import.issues {
            out.push_str(&format!("\n  - {issue}"));
        }
    }
    out
}

fn run_audit(layout: &phoenix_db::layout::Layout, limit: usize) -> anyhow::Result<(String, Value)> {
    use phoenix_eagle::{OriginalProblem as Problem, audit_originals};
    let mut missing = 0usize;
    let mut unverified = 0usize;
    let mut issues = Vec::new();
    let mut details = String::new();
    let checked = audit_originals(layout, |id, name, issue| {
        let status = match issue {
            Problem::Missing => {
                missing += 1;
                "missing"
            }
            Problem::Unverified => {
                unverified += 1;
                "unverified"
            }
        };
        if issues.len() < limit {
            issues.push(json!({"id": id, "name": name, "status": status}));
            details.push_str(&format!("\n{id} {status} {name:?}"));
        }
    })?;
    let omitted = missing + unverified - issues.len();
    if omitted > 0 {
        details.push_str(&format!(
            "\n{omitted} more issues omitted. Increase --limit to see them."
        ));
    }
    Ok((
        format!("{checked} checked, {missing} missing, {unverified} unverified{details}"),
        json!({"checked": checked, "missing": missing, "unverified": unverified, "issues": issues, "omitted": omitted}),
    ))
}

fn require_db<'a>(db: &'a Option<PathBuf>, command: &'a str) -> anyhow::Result<&'a Path> {
    db.as_deref()
        .ok_or_else(|| anyhow::anyhow!("{command} requires an existing library: pass --db <path>"))
}

fn active_layout(path: &Path) -> Result<phoenix_db::layout::Layout> {
    phoenix_db::layout::inspect(path, phoenix_db::layout::user_dir().as_deref())
        .map_err(|e| storage_error("check the active database", e))
}

/// Outcome of one adopt pass, used by the CLI output and the unit tests.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AdoptSummary {
    library: String,
    scanned_dirs: u64,
    parsed_items: u64,
    skipped_items: u64,
    upserted_items: usize,
    folders: usize,
    tags: usize,
    /// Eagle smart folders turned into Suzaku Smart Folder presets.
    smart_folders: phoenix_eagle::smart_folders::SmartFolderImport,
}

/// Adopts an Eagle `.library` (scan + tolerant parse + DB upsert) into `db_path`.
///
/// With `cache`, the per-item metadata is streamed from an Eagle NDJSON library cache file
/// instead of walking `images/*.info/`; the library directory itself is only read (its root
/// `metadata.json`), never written.
fn adopt_library(
    db_path: &Path,
    library_root: &Path,
    cache: Option<&Path>,
) -> Result<AdoptSummary> {
    PhoenixDb::with_adoption(db_path, cache.is_some(), |db| {
        adopt_into_db(db, library_root, cache)
    })
}

fn adopt_into_db(
    db: &mut PhoenixDb,
    library_root: &Path,
    cache: Option<&Path>,
) -> Result<AdoptSummary> {
    if !EagleScanner::is_valid_library(library_root) {
        return Err(PhoenixError::InvalidInput(format!(
            "not a valid Eagle library directory: {}",
            library_root.display()
        )));
    }
    let scanner = EagleScanner::new(library_root);
    let (root_meta, digest) =
        phoenix_eagle::root_meta::read_root_with_digest(&scanner.root_metadata_path())?;
    let mut flat = flatten_root_metadata(&root_meta);

    for group in &flat.tag_groups {
        db.upsert_tag_group(group)?;
    }
    // Match folders by Eagle id and allocate new ids inside one write transaction: the dense
    // ids `flatten_root_metadata` hands out are tree positions, and writing them as row ids
    // would overwrite folders the user or the desktop's Eagle sync created in the meantime.
    let flat_to_real = phoenix_db::folders::reconcile_eagle_folders(db, &flat.folders)?;
    flat.remap_folder_ids(&flat_to_real);
    // Remember which library these rows belong to; a re-adoption (by scan or cache) refreshes it.
    record_library_root(db, library_root)?;
    // Eagle smart folders become Suzaku presets once the folder rows exist (folder rules
    // resolve against them). Re-adopting only writes what changed in Eagle.
    let smart_folders = phoenix_eagle::smart_folders::import_smart_folders(db.conn(), &root_meta)?;

    let mut summary = match cache {
        Some(cache_path) => adopt_from_cache(db, library_root, &flat, cache_path),
        None => adopt_by_scan(db, library_root, &flat, scanner),
    }?;
    summary.smart_folders = smart_folders;
    phoenix_eagle::root_meta::remember_root(db.conn(), digest)?;
    Ok(summary)
}

fn plan_json(p: &phoenix_eagle::sync_back::SyncPlan) -> Value {
    let items = |list: &[phoenix_eagle::sync_back::PlannedItem]| -> Vec<Value> {
        list.iter()
            .take(200)
            .map(|i| json!({"id": i.eagle_id, "name": i.name, "fields": i.fields}))
            .collect()
    };
    json!({
        "new": p.new_items.len(), "changed": p.changed_items.len(), "deleted": p.deleted_items.len(),
        "conflicts": p.conflicts.len(), "missing_in_eagle": p.missing_in_eagle,
        "conflicting_edits": p.conflicting_edits.len(), "conflicting_deletions": p.conflicting_deletions.len(),
        "overwrite_conflicts": p.overwrite_conflicts,
        "edit_conflicts": items(&p.conflicting_edits.examples), "deletion_conflicts": items(&p.conflicting_deletions.examples),
        "unreadable": p.unreadable.len(), "new_folders": p.new_folders,
        "folders_changed": p.folders_changed, "tag_groups_changed": p.tag_groups_changed,
        "checked_items": p.checked_items, "resuming": p.resume_pending,
        "eagle_newer": p.eagle_newer.as_ref().map(|e| json!({"items": e.items, "capped": e.capped, "root_changed": e.root_changed})),
        "eagle_in_use": p.eagle_in_use,
        "new_items": items(&p.new_items.examples), "changed_items": items(&p.changed_items.examples),
        "deleted_items": items(&p.deleted_items.examples), "conflict_items": items(&p.conflicts.examples),
    })
}

fn run_sync_to_eagle(
    db_path: &Path,
    dry_run: bool,
    full: bool,
    allow_eagle_newer: bool,
    overwrite_conflicts: bool,
    keep_backups: Option<usize>,
) -> anyhow::Result<(String, Value)> {
    use phoenix_eagle::sync_back;
    let layout = active_layout(db_path)?;
    let db_path = layout.db_path.as_path();
    let root = layout
        .library_root
        .clone()
        .ok_or_else(|| anyhow::anyhow!("this database has no adopted Eagle library to sync to"))?;
    let mut opts = sync_back::SyncOptions::new(&layout.data_dir);
    opts.full = full;
    opts.allow_eagle_newer = allow_eagle_newer;
    opts.overwrite_conflicts = overwrite_conflicts;
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let mut last_phase = "";
    let mut progress = |p: &sync_back::Progress| {
        if p.phase != last_phase {
            eprintln!("{}…", p.phase);
            last_phase = p.phase;
        }
    };
    if dry_run {
        let plan = sync_back::plan(db_path, &root, &opts, &mut progress, &cancel)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut human = format!("Dry run: {}", plan.summary());
        if let Some(newer) = &plan.eagle_newer {
            human.push_str(&format!("\n{}", newer.summary()));
            if !allow_eagle_newer {
                human.push_str(" Import first before writing.");
            } else if newer.root_changed {
                human.push_str(" The merge can replace folder or tag group edits.");
            }
        }
        if plan.can_override_items() {
            let action = if plan.overwrite_conflicts {
                "Replace"
            } else {
                "Skip"
            };
            human.push_str(&format!(
                "\n{action} conflicting changes ({} edits, {} deletions).",
                plan.conflicting_edits.len(),
                plan.conflicting_deletions.len()
            ));
        }
        if let Some(reason) = &plan.eagle_in_use {
            human.push_str(&format!("\n{reason}"));
        }
        let mut machine = plan_json(&plan);
        machine["dry_run"] = json!(true);
        return Ok((human, machine));
    }
    let (plan, report) = sync_back::apply(db_path, &root, &opts, &mut progress, &cancel)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let pruned = keep_backups.map_or(0, |keep| sync_back::prune_backups(&layout.data_dir, keep));
    let human = format!(
        "Synced to Eagle: {} new, {} changed, {} deleted{}{}{}. Backup: {}",
        report.new_items,
        report.changed_items,
        report.deleted_items,
        if report.folders_written {
            ", folders written"
        } else {
            ""
        },
        if report.conflicts > 0 {
            format!(", {} skipped due to conflicts", report.conflicts)
        } else {
            String::new()
        },
        if report.skipped.is_empty() {
            String::new()
        } else {
            format!(", {} could not be written", report.skipped.len())
        },
        report
            .backup_dir
            .as_ref()
            .map_or("none".to_string(), |p| p.display().to_string()),
    );
    let mut machine = plan_json(&plan);
    machine["written"] = json!({
        "new": report.new_items, "changed": report.changed_items, "deleted": report.deleted_items,
        "folders": report.folders_written, "tag_groups": report.tag_groups_written,
        "conflicts": report.conflicts, "resumed": report.resumed,
        "skipped": report.skipped.examples, "skipped_total": report.skipped.len(),
        "backup": report.backup_dir.as_ref().map(|p| p.display().to_string()),
        "backups_pruned": pruned,
    });
    Ok((human, machine))
}

fn layout_json(layout: &phoenix_db::layout::Layout) -> Value {
    let drive = layout
        .library_root
        .as_deref()
        .map(phoenix_db::layout::drive_info);
    let snapshot = layout.snapshot_path();
    json!({
        "db": layout.db_path.display().to_string(),
        "data_dir": layout.data_dir.display().to_string(),
        "library_root": layout.library_root.as_ref().map(|p| p.display().to_string()),
        "portable": layout.portable,
        "db_in_library": layout.db_in_library,
        "drive": drive.as_ref().map(|d| d.detail.clone()),
        "recommend_local_db": drive.as_ref().is_some_and(|d| phoenix_db::layout::recommends_local_database(d.kind)),
        "snapshot": snapshot.is_file().then(|| snapshot.display().to_string()),
    })
}

fn run_storage(db_path: &Path, action: &StorageAction) -> anyhow::Result<(String, Value)> {
    use phoenix_db::layout as layout_mod;
    let user = layout_mod::user_dir();
    let mut progress = |line: &str| eprintln!("{line}");
    match action {
        StorageAction::Status => {
            let layout = layout_mod::inspect(db_path, user.as_deref())?;
            let human = if layout.portable {
                format!(
                    "Data folder {}; database {} ({})",
                    layout.data_dir.display(),
                    layout.db_path.display(),
                    if layout.db_in_library {
                        "in the library"
                    } else {
                        "kept on this computer; snapshot in the library"
                    }
                )
            } else {
                format!(
                    "Data beside the database in {} (not moved into a library folder yet)",
                    layout.data_dir.display()
                )
            };
            Ok((human, layout_json(&layout)))
        }
        StorageAction::Migrate {
            db_local,
            db_in_library,
        } => {
            let choice = if *db_local {
                Some(false)
            } else {
                db_in_library.then_some(true)
            };
            let (layout, report) =
                layout_mod::prepare_with(db_path, user.as_deref(), choice, &mut progress)?;
            let mut machine = layout_json(&layout);
            machine["migrated"] = json!(report.is_some());
            machine["backup"] = json!(
                report
                    .as_ref()
                    .and_then(|r| r.backup_dir.as_ref())
                    .map(|p| p.display().to_string())
            );
            let human = match &report {
                Some(r) => format!(
                    "Moved the library's data into {} ({} files, {} bytes copied). Old files kept in {}",
                    layout.data_dir.display(),
                    r.files_copied,
                    r.bytes_copied,
                    r.backup_dir
                        .as_ref()
                        .map_or("(none)".to_string(), |p| p.display().to_string())
                ),
                None => format!("Nothing to move: data is in {}", layout.data_dir.display()),
            };
            Ok((human, machine))
        }
        StorageAction::SetDbLocation { dir, in_library } => {
            let user =
                user.ok_or_else(|| anyhow::anyhow!("no per-user data directory on this machine"))?;
            let layout = layout_mod::inspect(db_path, Some(&user))?;
            let root = layout
                .library_root
                .clone()
                .ok_or_else(|| anyhow::anyhow!("this database has no library"))?;
            if !layout.portable {
                anyhow::bail!("run `storage migrate` first");
            }
            let target = match (dir, in_library) {
                (Some(dir), false) => Some(dir.clone()),
                (None, true) => None,
                _ => anyhow::bail!("pass --dir <local directory> or --in-library"),
            };
            layout_mod::set_pending_db_location(&user, &root, target)?;
            let (layout, report) =
                layout_mod::prepare(&layout.db_path, Some(&user), &mut progress)?;
            let human = format!("Database is now {}", layout.db_path.display());
            let mut machine = layout_json(&layout);
            machine["backup"] = json!(
                report
                    .and_then(|r| r.backup_dir)
                    .map(|p| p.display().to_string())
            );
            Ok((human, machine))
        }
        StorageAction::Snapshot => {
            let layout = layout_mod::inspect(db_path, user.as_deref())?;
            let snapshot = layout.snapshot_path();
            layout_mod::write_snapshot(&layout.db_path, &snapshot)?;
            Ok((
                format!("Wrote {}", snapshot.display()),
                layout_json(&layout),
            ))
        }
        StorageAction::RestoreSnapshot => {
            let offer = layout_mod::snapshot_offer(db_path, user.as_deref())?
                .ok_or_else(|| anyhow::anyhow!("No portable snapshot to restore here. Check --db and any local database location."))?;
            progress(&offer.description());
            layout_mod::restore_snapshot(&offer, user.as_deref())?;
            let layout = layout_mod::inspect(db_path, user.as_deref())?;
            Ok((
                format!("Restored {}", layout.db_path.display()),
                layout_json(&layout),
            ))
        }
        StorageAction::Backup { action } => run_storage_backup(db_path, user.as_deref(), action),
    }
}

fn resolve_cli_backup_dir(
    layout: &phoenix_db::layout::Layout,
    user: Option<&Path>,
    explicit_dest: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    if let Some(dest) = explicit_dest {
        return Ok(dest.to_path_buf());
    }
    let prefs = match user {
        Some(u) => {
            let settings_path = u.join(phoenix_db::layout::DESKTOP_SETTINGS_FILE);
            // Fail closed on corrupt or symlinked desktop_settings.json; only a missing file
            // falls back to BackupPrefs::default().
            phoenix_db::layout::read_backup_prefs(&settings_path)?
        }
        None => phoenix_db::layout::BackupPrefs::default(),
    };
    Ok(phoenix_db::layout::resolve_backup_dir(
        &prefs,
        user,
        &layout.db_path,
        layout.library_root.as_deref(),
    )?)
}

fn run_storage_backup(
    db_path: &Path,
    user: Option<&Path>,
    action: &BackupAction,
) -> anyhow::Result<(String, Value)> {
    use phoenix_db::layout as layout_mod;
    let layout = layout_mod::inspect(db_path, user)?;
    match action {
        BackupAction::Create { dest, reason, keep } => {
            let dest_dir = resolve_cli_backup_dir(&layout, user, dest.as_deref())?;
            let report = layout_mod::create_backup(
                &layout.db_path,
                &dest_dir,
                layout_mod::BackupOptions {
                    reason: reason.to_reason(),
                    retention_count: *keep,
                    now_ms: None,
                },
            )?;
            let human = format!(
                "Created {} backup {} ({} items, {} bytes{}; pruned {})",
                report.entry.metadata.reason.label(),
                report.entry.path.display(),
                report.entry.metadata.item_count,
                report.entry.metadata.size_bytes,
                report
                    .entry
                    .metadata
                    .sha256
                    .as_deref()
                    .map(|h| format!(", sha256 {}", &h[..12.min(h.len())]))
                    .unwrap_or_default(),
                report.pruned.len(),
            );
            let machine = json!({
                "backup": report.entry,
                "pruned": report.pruned.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            });
            Ok((human, machine))
        }
        BackupAction::List { dest } => {
            let dest_dir = resolve_cli_backup_dir(&layout, user, dest.as_deref())?;
            let (library_id, _) =
                layout_mod::library_identity(&layout.db_path, layout.library_root.as_deref());
            let entries = layout_mod::list_backups(&dest_dir, Some(&library_id))?;
            let human = if entries.is_empty() {
                format!("No backups found in {}", dest_dir.display())
            } else {
                entries
                    .iter()
                    .map(|e| {
                        format!(
                            "{}  {:11}  {:>6} items  {:>9} bytes  {}",
                            phoenix_core::time::format_utc_display(e.metadata.created_at_ms),
                            e.metadata.reason.label(),
                            e.metadata.item_count,
                            e.metadata.size_bytes,
                            e.path.display()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let machine = json!({
                "destination": dest_dir.display().to_string(),
                "count": entries.len(),
                "backups": entries,
            });
            Ok((human, machine))
        }
        BackupAction::Restore { snapshot, dest } => {
            let safety_dir = match dest.as_deref() {
                Some(d) => d.to_path_buf(),
                None => snapshot
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .map_or_else(|| resolve_cli_backup_dir(&layout, user, None), Ok)?,
            };
            let report = layout_mod::restore_backup(&layout.db_path, snapshot, &safety_dir, user)?;
            let human = format!(
                "Restored {} from {} ({} items). Pre-Restore safety backup saved to {}",
                report.restored_db.display(),
                report.source_backup.display(),
                report.item_count,
                report.pre_restore_backup.path.display(),
            );
            let machine = json!({
                "restored": report,
            });
            Ok((human, machine))
        }
    }
}

/// Records the adopted Eagle library root in `schema_meta` so later exports/imports can find it.
fn record_library_root(db: &PhoenixDb, library_root: &Path) -> Result<()> {
    let value = library_root.display().to_string();
    db.conn()
        .execute(
            "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [value.as_str()],
        )
        .map_err(|e| storage_error("record library root", e))?;
    Ok(())
}

/// Adopts by walking every `images/<ID>.info/` directory and parsing its `metadata.json`.
fn adopt_by_scan(
    db: &mut PhoenixDb,
    library_root: &Path,
    flat: &FlattenedEagleRoot,
    scanner: EagleScanner,
) -> Result<AdoptSummary> {
    let (scanned, progress) = scanner.scan_parallel(|_| {})?;

    // Tolerant re-parse of each scanned item so we can collect every referenced tag
    // before any item row is written (item upserts require all tag ids to exist).
    let mut parsed: Vec<EagleItemMetadata> = Vec::with_capacity(scanned.len());
    let mut tag_names: BTreeSet<String> = flat.tag_to_group.keys().cloned().collect();
    for scanned_item in &scanned {
        let bytes = match std::fs::read(&scanned_item.metadata_path) {
            Ok(bytes) => bytes,
            Err(_) => continue, // scanner already counted this directory as skipped
        };
        if let Ok(meta) = parse_item_metadata_bytes(&bytes) {
            tag_names.extend(meta.tags.iter().cloned());
            parsed.push(meta);
        }
    }

    let mut tag_lookup: HashMap<String, TagId> = HashMap::new();
    for name in &tag_names {
        let tag_id = db.upsert_tag(&Tag {
            id: TagId(0),
            name: name.clone(),
            group_id: flat.tag_to_group.get(name).copied(),
            parent_id: None,
        })?;
        tag_lookup.insert(name.clone(), tag_id);
    }

    let import_ts = now_ms();
    // Identity comes from the Eagle id, never the scan position: adopting into a populated DB
    // keeps every existing row's id (op-log entries reference them) and gives only items the
    // DB has never seen a fresh id. Ids are allocated inside the write transaction (see
    // `write_adopted_items`), never up front: the desktop's Eagle sync and the daemon allocate
    // from the same table while this runs.
    let upserted_items = write_adopted_chunk(db, &parsed, flat, &tag_lookup, import_ts)?;

    Ok(AdoptSummary {
        library: library_root.display().to_string(),
        scanned_dirs: progress.scanned_dirs,
        parsed_items: progress.parsed_items,
        skipped_items: progress.skipped_items,
        upserted_items,
        folders: flat.folders.len(),
        tags: tag_lookup.len(),
        smart_folders: Default::default(),
    })
}

/// Items per chunk when streaming an Eagle NDJSON cache. Matches the DB's own batch size so a
/// chunk is one `upsert_items_batch` transaction (10k rows/tx, bounded memory).
const CACHE_CHUNK_ITEMS: usize = 10_000;

/// How often (in items) the cache stream reports progress on stderr. stdout carries the
/// command result (JSON with `--json`), so progress always goes to stderr.
const CACHE_PROGRESS_EVERY: u64 = 100_000;

/// Adopts by streaming an Eagle NDJSON library cache: one `metadata.json` object per line,
/// read-only, in chunks of [`CACHE_CHUNK_ITEMS`] items.
fn adopt_from_cache(
    db: &mut PhoenixDb,
    library_root: &Path,
    flat: &FlattenedEagleRoot,
    cache_path: &Path,
) -> Result<AdoptSummary> {
    // Every tag the root metadata knows about already gets an id, so the common case needs no
    // per-chunk tag insert at all.
    let mut tag_lookup = pre_upsert_root_tags(db, flat)?;

    let import_ts = now_ms();
    let mut chunk: Vec<EagleItemMetadata> = Vec::with_capacity(CACHE_CHUNK_ITEMS);
    let mut upserted_items: usize = 0;
    let mut streamed: u64 = 0;

    let progress = EagleScanner::stream_ndjson_cache(cache_path, |meta| {
        chunk.push(meta);
        streamed += 1;
        if chunk.len() >= CACHE_CHUNK_ITEMS {
            upserted_items += flush_cache_chunk(db, flat, &mut tag_lookup, &mut chunk, import_ts)?;
        }
        if streamed.is_multiple_of(CACHE_PROGRESS_EVERY) {
            eprintln!(
                "suzaku adopt: streamed {streamed} cache items, {upserted_items} written to the library db"
            );
        }
        Ok(())
    })?;
    if !chunk.is_empty() {
        upserted_items += flush_cache_chunk(db, flat, &mut tag_lookup, &mut chunk, import_ts)?;
    }

    Ok(AdoptSummary {
        library: library_root.display().to_string(),
        scanned_dirs: progress.scanned_dirs,
        parsed_items: progress.parsed_items,
        skipped_items: progress.skipped_items,
        upserted_items,
        folders: flat.folders.len(),
        tags: tag_lookup.len(),
        smart_folders: Default::default(),
    })
}

/// Inserts every tag named by the root `metadata.json` tag groups, returning their ids.
fn pre_upsert_root_tags(
    db: &mut PhoenixDb,
    flat: &FlattenedEagleRoot,
) -> Result<HashMap<String, TagId>> {
    let mut tag_lookup = HashMap::with_capacity(flat.tag_to_group.len());
    for (name, group_id) in &flat.tag_to_group {
        let tag_id = db.upsert_tag(&Tag {
            id: TagId(0),
            name: name.clone(),
            group_id: Some(*group_id),
            parent_id: None,
        })?;
        tag_lookup.insert(name.clone(), tag_id);
    }
    Ok(tag_lookup)
}

/// Writes one chunk of streamed cache items: tags first (a batch insert in one transaction),
/// then the items through [`write_adopted_chunk`].
fn flush_cache_chunk(
    db: &mut PhoenixDb,
    flat: &FlattenedEagleRoot,
    tag_lookup: &mut HashMap<String, TagId>,
    chunk: &mut Vec<EagleItemMetadata>,
    import_ts: i64,
) -> Result<usize> {
    insert_missing_tags(db, flat, tag_lookup, chunk)?;
    let metas = std::mem::take(chunk);
    let written = write_adopted_chunk(db, &metas, flat, tag_lookup, import_ts)?;
    *chunk = metas;
    chunk.clear();
    Ok(written)
}

/// Writes adopted items through [`write_adopted_items`]: Eagle ids that already have a row keep
/// that row's id, Suzaku-only state and Suzaku-edited fields (and the edit mask is restored, so
/// a re-adopt never marks Eagle's values as Suzaku edits); new ones get ids allocated inside
/// the write transaction.
fn write_adopted_chunk(
    db: &mut PhoenixDb,
    metas: &[EagleItemMetadata],
    flat: &FlattenedEagleRoot,
    tag_lookup: &HashMap<String, TagId>,
    import_ts: i64,
) -> Result<usize> {
    write_adopted_eagle_items(
        db,
        metas,
        |meta| meta.id.as_str(),
        |meta| (meta.last_modified(), meta.is_deleted),
        |meta, id| to_phoenix_item(meta, id, &flat.eagle_folder_id_to, tag_lookup, import_ts),
    )
}

/// Batch-inserts the chunk's tag names that have no id yet, in one transaction, so an item
/// upsert never references a tag row that does not exist. Tags known to the root metadata keep
/// their group; tags only seen on items are created ungrouped.
fn insert_missing_tags(
    db: &mut PhoenixDb,
    flat: &FlattenedEagleRoot,
    tag_lookup: &mut HashMap<String, TagId>,
    chunk: &[EagleItemMetadata],
) -> Result<()> {
    let mut missing: BTreeSet<&str> = BTreeSet::new();
    for meta in chunk {
        for name in &meta.tags {
            if !tag_lookup.contains_key(name.as_str()) {
                missing.insert(name.as_str());
            }
        }
    }
    if missing.is_empty() {
        return Ok(());
    }

    let tx = db
        .conn_mut()
        .transaction()
        .map_err(|e| storage_error("begin cache tag insert tx", e))?;
    for name in missing {
        let group_id = flat.tag_to_group.get(name).map(|group| i64::from(group.0));
        let id: i64 = tx
            .query_row(
                "INSERT INTO tags (name, group_id)
                 VALUES (?1, ?2)
                 ON CONFLICT(name) DO UPDATE SET group_id = excluded.group_id
                 RETURNING id",
                (name, group_id),
                |row| row.get(0),
            )
            .map_err(|e| storage_error("upsert cache tag", e))?;
        tag_lookup.insert(name.to_owned(), TagId(id as u32));
    }
    tx.commit()
        .map_err(|e| storage_error("commit cache tag insert tx", e))?;
    Ok(())
}

fn storage_error<T: std::fmt::Display>(context: &str, error: T) -> PhoenixError {
    PhoenixError::Storage(format!("{context}: {error}"))
}

fn row_id<E: std::fmt::Display>(
    value: std::result::Result<i64, E>,
    context: &str,
) -> Result<ItemId> {
    let value = value.map_err(|e| storage_error(context, e))?;
    u32::try_from(value)
        .map(ItemId)
        .map_err(|_| PhoenixError::Storage(format!("{context} {value} is out of range")))
}

/// Every stored item id in ascending order. Trash purges leave gaps, so this queries the
/// rows directly instead of assuming ids `1..=count`.
fn item_ids(db: &PhoenixDb) -> Result<Vec<ItemId>> {
    let mut stmt = db
        .conn()
        .prepare("SELECT id FROM items ORDER BY id")
        .map_err(|e| storage_error("prepare item id scan", e))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| storage_error("scan item ids", e))?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next().map_err(|e| storage_error("read item id", e))? {
        ids.push(row_id(row.get(0), "item id")?);
    }
    Ok(ids)
}

/// Reads every item row (whatever ids the table holds) with folders/tags/palettes attached.
fn load_all_items(db: &PhoenixDb) -> Result<Vec<Item>> {
    let ids = item_ids(db)?;
    let mut items = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(item) = db.get_item(id)? {
            items.push(item);
        }
    }
    Ok(items)
}

fn check_export_destination(dest: &Path, adopted: Option<&Path>) -> Result<()> {
    // Resolve aliases before comparing. For a new export, inspect the nearest
    // existing directory without creating even the first destination folder.
    let absolute = std::path::absolute(dest)?;
    let mut parent = absolute.as_path();
    let real = loop {
        match parent.canonicalize() {
            Ok(path) => break path,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && parent.file_name().is_some() => {
                phoenix_db::layout::require_plain(parent)?;
                parent = parent.parent().ok_or(e)?;
            }
            Err(e) => return Err(e.into()),
        }
    };
    let adopted = adopted.map(Path::canonicalize).transpose()?;
    for dir in real.ancestors() {
        if adopted.as_deref() == Some(dir)
            || phoenix_db::layout::library_data_dir(dir)
                .join(phoenix_db::layout::MANIFEST_FILE)
                .try_exists()?
        {
            return Err(PhoenixError::InvalidInput(
                "Choose a separate export destination. For an adopted library, use sync-to-eagle --dry-run first.".into(),
            ));
        }
    }
    Ok(())
}

fn run_export(
    db_path: &Path,
    dest: &Path,
    mode: ExportMode,
    source: Option<&Path>,
) -> Result<Value> {
    let layout = active_layout(db_path)?;
    check_export_destination(dest, layout.library_root.as_deref())?;
    let db = PhoenixDb::open(&layout.db_path)?;
    let folders = db.list_folders()?;
    let items = load_all_items(&db)?;
    let tag_names: HashMap<TagId, String> = db
        .list_tags()?
        .into_iter()
        .map(|tag| (tag.id, tag.name))
        .collect();
    let folder_eagle_ids: HashMap<FolderId, String> = folders
        .iter()
        .filter_map(|folder| {
            folder
                .eagle_id
                .as_ref()
                .map(|eagle_id| (folder.id, eagle_id.0.clone()))
        })
        .collect();
    // `source_root` supplies the media for the new-folder modes. An in-place export
    // rewrites the library it points at, so `dest` is its own source; without a source
    // the new-folder modes export metadata only.
    let source_root = source
        .map(Path::to_path_buf)
        .or_else(|| (mode == ExportMode::InPlaceWithBackup).then(|| dest.to_path_buf()));
    // Preserve smart folders, tag groups and unknown root keys when the source library
    // is readable; a missing or malformed root metadata must not block the export.
    let root_metadata = source_root
        .as_deref()
        .and_then(|root| parse_root_metadata_file(&root.join("metadata.json")).ok());
    let comments = phoenix_db::comments::all_comments(db.conn())?;
    let exporter = DefaultEagleExporter {
        source_root,
        tag_names,
        folder_eagle_ids,
        comments,
        root_metadata,
    };
    let written = exporter.export_library(dest, mode, &folders, &items)?;
    Ok(json!({
        "dest": dest.display().to_string(),
        "mode": match mode {
            ExportMode::InPlaceWithBackup => "in-place",
            ExportMode::NewFolderHardlink => "hardlink",
            ExportMode::NewFolderCopy => "copy",
        },
        "items": items.len(),
        "folders": folders.len(),
        "written": written,
    }))
}

async fn daemon_status(base_url: &str) -> Result<Value> {
    let url = format!("{}/health", base_url.trim_end_matches('/'));
    let response = reqwest::get(&url)
        .await
        .map_err(|e| PhoenixError::Protocol(format!("GET {url} failed: {e}")))?;
    if !response.status().is_success() {
        return Err(PhoenixError::Protocol(format!(
            "GET {url} returned {}",
            response.status()
        )));
    }
    let value: Value = response
        .json()
        .await
        .map_err(|e| PhoenixError::Protocol(format!("decode {url}: {e}")))?;
    Ok(json!({
        "ok": value.get("ok").and_then(Value::as_bool).unwrap_or(false),
        "service": value.get("service").and_then(Value::as_str).unwrap_or("unknown"),
        "version": value.get("version").and_then(Value::as_str).unwrap_or("unknown"),
        "epoch": value.get("epoch").and_then(Value::as_u64).unwrap_or(0),
    }))
}

/// Returns tag ids whose subtree (itself or any descendant via `tags.parent_id`) has at least
/// one item assignment total and ZERO item assignments on unlocked items. Both leaf vault-only
/// tags and 0-direct-item parent container tags whose only children are vault-only are hidden.
/// Cycle-safe, matching `phoenixd`'s `hidden_tag_ids_in_conn`.
fn hidden_vault_tag_ids(
    db: &PhoenixDb,
    locked_folders: &HashSet<FolderId>,
) -> Result<HashSet<TagId>> {
    if locked_folders.is_empty() {
        return Ok(HashSet::new());
    }
    let conn = db.conn();
    let mut parent_of: HashMap<TagId, Option<TagId>> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, parent_id FROM tags")
            .map_err(|e| storage_error("prepare tag parents", e))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    TagId(row.get::<_, u32>(0)?),
                    row.get::<_, Option<u32>>(1)?.map(TagId),
                ))
            })
            .map_err(|e| storage_error("query tag parents", e))?;
        for row in rows {
            let (id, pid) = row.map_err(|e| storage_error("read tag parent", e))?;
            parent_of.insert(id, pid);
        }
    }
    if parent_of.is_empty() {
        return Ok(HashSet::new());
    }

    let mut direct_any: Vec<TagId> = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT DISTINCT tag_id FROM item_tags")
            .map_err(|e| storage_error("prepare assigned tags", e))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, u32>(0).map(TagId))
            .map_err(|e| storage_error("query assigned tags", e))?;
        for row in rows {
            direct_any.push(row.map_err(|e| storage_error("read assigned tag", e))?);
        }
    }
    if direct_any.is_empty() {
        return Ok(HashSet::new());
    }

    let locked_json =
        serde_json::to_string(&locked_folders.iter().map(|f| f.0).collect::<Vec<_>>())
            .map_err(|e| storage_error("encode locked folder ids", e))?;
    let mut direct_unlocked: Vec<TagId> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT it.tag_id FROM item_tags it
                 WHERE NOT EXISTS (
                     SELECT 1 FROM item_folders lf
                     WHERE lf.item_id = it.item_id
                       AND lf.folder_id IN (SELECT value FROM json_each(?1))
                 )",
            )
            .map_err(|e| storage_error("prepare unlocked assigned tags", e))?;
        let rows = stmt
            .query_map([locked_json], |row| row.get::<_, u32>(0).map(TagId))
            .map_err(|e| storage_error("query unlocked assigned tags", e))?;
        for row in rows {
            direct_unlocked.push(row.map_err(|e| storage_error("read unlocked assigned tag", e))?);
        }
    }

    let propagate = |seeds: &[TagId]| -> HashSet<TagId> {
        let mut out = HashSet::with_capacity(seeds.len());
        for &seed in seeds {
            let mut cur = Some(seed);
            while let Some(tid) = cur {
                if !out.insert(tid) {
                    break;
                }
                cur = parent_of.get(&tid).copied().flatten();
            }
        }
        out
    };
    let subtree_any = propagate(&direct_any);
    let subtree_unlocked = propagate(&direct_unlocked);
    Ok(subtree_any.difference(&subtree_unlocked).copied().collect())
}

#[cfg(test)]
fn run_status_local(db_path: &Path) -> Result<Value> {
    run_status_local_with_locked(db_path, false)
}

fn run_status_local_with_locked(db_path: &Path, include_locked: bool) -> Result<Value> {
    let db = PhoenixDb::open(db_path)?;
    let locked_set = if include_locked {
        HashSet::new()
    } else {
        phoenix_db::folders::all_protected_folder_ids_in_conn(db.conn())?
    };
    let (items, folders, tags) = if locked_set.is_empty() {
        (
            db.count_items(false)?,
            db.list_folders()?.len(),
            db.list_tags()?.len(),
        )
    } else {
        let locked_json =
            serde_json::to_string(&locked_set.iter().map(|f| f.0).collect::<Vec<_>>())
                .map_err(|e| storage_error("encode locked folder ids", e))?;
        let visible_items: u64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM items i
                 WHERE i.trashed_at_ms IS NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM item_folders lf
                       WHERE lf.item_id = i.id
                         AND lf.folder_id IN (SELECT value FROM json_each(?1))
                   )",
                [locked_json],
                |row| row.get(0),
            )
            .map_err(|e| storage_error("count unlocked items", e))?;
        let visible_folders = db
            .list_folders()?
            .into_iter()
            .filter(|f| !locked_set.contains(&f.id))
            .count();
        let hidden_tags = hidden_vault_tag_ids(&db, &locked_set)?;
        let visible_tags = db
            .list_tags()?
            .into_iter()
            .filter(|t| !hidden_tags.contains(&t.id))
            .count();
        (visible_items, visible_folders, visible_tags)
    };
    Ok(json!({
        "ok": true,
        "service": "suzaku-cli (local db)",
        "version": env!("CARGO_PKG_VERSION"),
        "items": items,
        "folders": folders,
        "tags": tags,
    }))
}

/// Runs a DSL query against the local DB: hydrates a `LibraryIndex`, evaluates the
/// structural filters in memory, and intersects with FTS5 hits for the free-text part.
#[cfg(test)]
fn run_query(db_path: &Path, expr: &str, limit: usize) -> Result<Value> {
    run_query_with_locked(db_path, expr, limit, false)
}

fn run_query_with_locked(
    db_path: &Path,
    expr: &str,
    limit: usize,
    include_locked: bool,
) -> Result<Value> {
    let db = PhoenixDb::open(db_path)?;
    let locked_set = if include_locked {
        HashSet::new()
    } else {
        phoenix_db::folders::all_protected_folder_ids_in_conn(db.conn())?
    };
    let hidden_tags = hidden_vault_tag_ids(&db, &locked_set)?;
    let folders: Vec<_> = db
        .list_folders()?
        .into_iter()
        .filter(|f| !locked_set.contains(&f.id))
        .collect();
    let tags: Vec<_> = db
        .list_tags()?
        .into_iter()
        .filter(|t| !hidden_tags.contains(&t.id))
        .collect();
    let items: Vec<_> = load_all_items(&db)?
        .into_iter()
        .filter(|item| !item.folders.iter().any(|fid| locked_set.contains(fid)))
        .collect();
    let index = LibraryIndex::build_from_items_with_tags(&items, &folders, &tags);

    let tag_lookup: HashMap<String, TagId> = tags.iter().map(|t| (t.name.clone(), t.id)).collect();
    let folder_lookup: HashMap<String, FolderId> =
        folders.iter().map(|f| (f.name.clone(), f.id)).collect();

    // Shared DSL (`phoenix_core::ParsedQuery`). The index evaluates everything a `Query` can
    // carry; the upper rating bound and `is:unsorted` are applied below from the loaded rows.
    let parsed = ParsedQuery::parse(expr)?;
    let query = parsed.to_query(&tag_lookup, &folder_lookup)?;
    let post_filter: Option<HashMap<u32, &Item>> = parsed
        .needs_post_filter()
        .then(|| items.iter().map(|item| (item.id.0, item)).collect());
    let gps_filter: Option<(bool, HashSet<u32>)> =
        if parsed.has_gps.is_some() || parsed.gps_bbox.is_some() {
            if parsed.has_gps == Some(false) && parsed.gps_bbox.is_some() {
                Some((true, HashSet::new()))
            } else if parsed.has_gps == Some(false) {
                let geotagged = phoenix_db::exif::query_matching_item_ids(
                    db.conn(),
                    &phoenix_db::exif::ExifSqlFilter {
                        has_gps: Some(true),
                        ..phoenix_db::exif::ExifSqlFilter::default()
                    },
                )?;
                Some((false, geotagged.into_iter().collect()))
            } else {
                let hits = phoenix_db::exif::query_matching_item_ids(
                    db.conn(),
                    &phoenix_db::exif::ExifSqlFilter {
                        has_gps: parsed.has_gps,
                        gps_bbox: parsed.gps_bbox,
                        ..phoenix_db::exif::ExifSqlFilter::default()
                    },
                )?;
                Some((true, hits.into_iter().collect()))
            }
        } else {
            None
        };
    let keep = |id: &u32| {
        let gps_ok = match &gps_filter {
            None => true,
            Some((true, set)) => set.contains(id),
            Some((false, set)) => !set.contains(id),
        };
        if !gps_ok {
            return false;
        }
        match &post_filter {
            None => true,
            Some(by_id) => by_id.get(id).is_some_and(|item| {
                parsed.rating_matches(item.rating)
                    && (!parsed.unsorted_only || item.folders.is_empty())
                    && parsed.date_matches(item.created_at_ms)
                    && parsed.shape_matches(item.width, item.height)
            }),
        }
    };

    // Precompute FTS hits for the free-text part. The index requires a prebuilt
    // roaring hit bitmap to apply `text_query` itself; the CLI intersects the ordered
    // index result with the hit set instead, preserving the index's sort order.
    let text_ids: Option<HashSet<u32>> = match query.filter.text_query.as_deref() {
        Some(text) if !text.trim().is_empty() => {
            let ids = db.search_fts(text, 1_000_000)?;
            Some(ids.into_iter().map(|id| id.0).collect())
        }
        _ => None,
    };

    let mut indexed_query = query.clone();
    indexed_query.filter.text_query = None;
    let snapshot = index.execute_query(&indexed_query, None)?;

    let matched: Vec<u32> = snapshot
        .as_ids()
        .iter()
        .copied()
        .filter(|id| text_ids.as_ref().is_none_or(|hits| hits.contains(id)))
        .filter(|id| keep(id))
        .collect();
    let total = matched.len() as u32;

    let mut out = Vec::new();
    for &id in matched.iter().take(limit) {
        if let Some(item) = db.get_item(ItemId(id))? {
            out.push(item_to_json(&item));
        }
    }
    // `snapshot` is already ordered by the requested sort; re-sorting here would
    // discard it (e.g. `sort:name` or the default newest-first).
    Ok(json!({ "total": total, "limit": limit, "items": out }))
}

fn item_to_json(item: &Item) -> Value {
    json!({
        "id": item.id.0,
        "eagle_id": item.eagle_id.0,
        "name": item.name,
        "ext": item.ext,
        "kind": item.kind.as_str(),
        "size_bytes": item.size_bytes,
        "width": item.width,
        "height": item.height,
        "rating": item.rating,
        "created_at_ms": item.created_at_ms,
        "modified_at_ms": item.modified_at_ms,
        "folders": item.folders.iter().map(|f| f.0).collect::<Vec<_>>(),
    })
}

/// Scans the DB's stored content hashes and prints duplicate clusters: exact groups by
/// BLAKE3, near groups by perceptual hash within `max_hamming` bits.
#[cfg(test)]
fn run_dedupe(db_path: &Path, max_hamming: u32) -> Result<Value> {
    run_dedupe_with_locked(db_path, max_hamming, false)
}

fn run_dedupe_with_locked(db_path: &Path, max_hamming: u32, include_locked: bool) -> Result<Value> {
    let db = PhoenixDb::open(db_path)?;
    let locked_set: HashSet<FolderId> = if include_locked {
        HashSet::new()
    } else {
        phoenix_db::folders::all_protected_folder_ids_in_conn(db.conn())?
            .into_iter()
            .collect()
    };
    let items: Vec<_> = load_all_items(&db)?
        .into_iter()
        .filter(|item| !item.folders.iter().any(|fid| locked_set.contains(fid)))
        .collect();

    let mut by_blake3: BTreeMap<[u8; 32], Vec<ItemId>> = BTreeMap::new();
    let mut near_index = MihIndex::default();
    for item in &items {
        if let Some(hash) = item.blake3_hash {
            by_blake3.entry(hash).or_default().push(item.id);
        }
        if let Some(phash) = item.phash {
            near_index.insert(item.id, phash);
        }
    }
    let names: HashMap<ItemId, &str> = items.iter().map(|i| (i.id, i.name.as_str())).collect();

    let exact_clusters: Vec<Value> = by_blake3
        .values()
        .filter(|ids| ids.len() > 1)
        .map(|ids| {
            json!({
                "representative": ids[0].0,
                "count": ids.len(),
                "members": ids.iter().map(|id| member_json(*id, &names)).collect::<Vec<_>>(),
            })
        })
        .collect();

    let near_clusters: Vec<Value> = cluster_near_duplicates(&near_index, max_hamming)
        .iter()
        .map(|group| {
            let mut members = vec![member_json(group.representative, &names)];
            for (id, distance) in &group.members {
                let mut member = member_json(*id, &names);
                member["distance"] = json!(distance);
                members.push(member);
            }
            json!({ "count": members.len(), "members": members })
        })
        .collect();

    Ok(json!({
        "items_scanned": items.len(),
        "max_hamming": max_hamming,
        "exact_clusters": exact_clusters,
        "near_clusters": near_clusters,
    }))
}

fn member_json(id: ItemId, names: &HashMap<ItemId, &str>) -> Value {
    json!({ "id": id.0, "name": names.get(&id).copied() })
}

/// Mints a one-time pairing ticket and renders its URI + QR payload.
///
/// Minting is local and offline: the single-use challenge is held by this process's
/// [`PairingManager`], so no running daemon knows it. `persist` writes the complete
/// ticket (challenge included) to `path` for hand-off to a daemon or test harness.
fn run_pair(node_id: &str, persist: Option<&Path>) -> Result<Value> {
    let mut manager = PairingManager::new()?;
    let now = now_ms();
    let ticket = manager.mint_ticket(node_id, None, None, now, DEFAULT_TTL_MS);
    let uri = encode_pairing_uri(&ticket)?;
    let qr_payload = encode_pairing_qr_payload(&ticket)?;
    if let Some(path) = persist {
        let bytes = serde_json::to_vec_pretty(&ticket).map_err(|e| {
            PhoenixError::InvalidInput(format!("encode pairing ticket for persist: {e}"))
        })?;
        write_private_file(path, &bytes)?;
    }
    Ok(json!({
        "uri": uri,
        "qr_payload": qr_payload,
        "daemon_node_id": ticket.daemon_node_id,
        "expires_at_ms": ticket.expires_at_ms,
        "ttl_ms": DEFAULT_TTL_MS,
        // The ticket is not registered with any daemon's pairing manager.
        "mode": "local-offline",
        "persisted": persist.map(|path| path.display().to_string()),
    }))
}

/// Writes `bytes` to `path` atomically (temp file + rename), readable only by the owner:
/// a pairing ticket's challenge is a secret until it expires.
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    // Created `0600` before the secret is written, never through a pre-existing temp file.
    phoenix_core::atomic_fs::write(
        path,
        bytes,
        phoenix_core::atomic_fs::WriteOptions::DURABLE
            .private()
            .create_parent(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{ContentRating, MediaKind, Provenance, TagAssignment};
    use phoenix_core::{Query, SortDir, SortKey, TagPredicate, parse_query_dsl};
    use phoenix_remote::pairing::decode_pairing_uri;
    use tempfile::TempDir;

    fn parse(args: &[&str]) -> Cli {
        Cli::parse_from(args)
    }

    // ---- argument parsing ----

    #[test]
    fn parses_global_flags_and_adopt() {
        let cli = parse(&["phoenix", "--db", "lib.db", "--json", "adopt", "/tmp/eagle"]);
        assert_eq!(cli.db.as_deref(), Some(Path::new("lib.db")));
        assert!(cli.json);
        assert!(cli.daemon_url.is_none());
        match cli.command {
            Command::Adopt { path, cache, .. } => {
                assert_eq!(path, PathBuf::from("/tmp/eagle"));
                assert!(cache.is_none());
            }
            other => panic!("expected Adopt, got {other:?}"),
        }

        // `--cache` points at an Eagle NDJSON library cache, never at the library itself.
        let cli = parse(&[
            "phoenix",
            "--db",
            "lib.db",
            "adopt",
            "/tmp/eagle",
            "--cache",
            "/tmp/library-caches/12b77f2f.txt",
        ]);
        match cli.command {
            Command::Adopt { path, cache, .. } => {
                assert_eq!(path, PathBuf::from("/tmp/eagle"));
                assert_eq!(
                    cache,
                    Some(PathBuf::from("/tmp/library-caches/12b77f2f.txt"))
                );
            }
            other => panic!("expected Adopt, got {other:?}"),
        }
    }

    #[test]
    fn parses_export_and_all_modes() {
        let cli = parse(&["phoenix", "--db", "lib.db", "export", "/tmp/out"]);
        match cli.command {
            Command::Export { dest, mode, source } => {
                assert_eq!(dest, PathBuf::from("/tmp/out"));
                assert_eq!(mode, ExportCliMode::InPlace);
                assert!(source.is_none());
            }
            other => panic!("expected Export, got {other:?}"),
        }
        for (flag, expected) in [
            ("in-place", ExportCliMode::InPlace),
            ("hardlink", ExportCliMode::Hardlink),
            ("copy", ExportCliMode::Copy),
        ] {
            let cli = parse(&["phoenix", "export", "/tmp/out", "--mode", flag]);
            match cli.command {
                Command::Export { mode, .. } => assert_eq!(mode, expected),
                other => panic!("expected Export, got {other:?}"),
            }
        }
        let cli = parse(&[
            "phoenix",
            "export",
            "/tmp/out",
            "--mode",
            "copy",
            "--source",
            "/tmp/eagle",
        ]);
        match cli.command {
            Command::Export { source, .. } => {
                assert_eq!(source, Some(PathBuf::from("/tmp/eagle")));
            }
            other => panic!("expected Export, got {other:?}"),
        }
        assert!(Cli::try_parse_from(["phoenix", "export", "/tmp/out", "--mode", "bogus"]).is_err());
    }

    #[test]
    fn parses_pair_arguments() {
        let cli = parse(&["suzaku", "pair"]);
        match cli.command {
            Command::Pair { node_id, persist } => {
                assert_eq!(node_id, "suzaku-cli");
                assert!(persist.is_none());
            }
            other => panic!("expected Pair, got {other:?}"),
        }
        let cli = parse(&[
            "phoenix",
            "pair",
            "--node-id",
            "daemon-node",
            "--persist",
            "/tmp/ticket.json",
        ]);
        match cli.command {
            Command::Pair { node_id, persist } => {
                assert_eq!(node_id, "daemon-node");
                assert_eq!(persist, Some(PathBuf::from("/tmp/ticket.json")));
            }
            other => panic!("expected Pair, got {other:?}"),
        }
    }

    #[test]
    fn parses_status_query_and_dedupe_arguments() {
        let cli = parse(&["phoenix", "--daemon-url", "https://d.example", "status"]);
        assert_eq!(cli.daemon_url.as_deref(), Some("https://d.example"));
        assert!(matches!(cli.command, Command::Status));

        let cli = parse(&["phoenix", "query", "tag:cat", "--limit", "50"]);
        match cli.command {
            Command::Query { expr, limit } => {
                assert_eq!(expr, "tag:cat");
                assert_eq!(limit, 50);
            }
            other => panic!("expected Query, got {other:?}"),
        }

        let cli = parse(&["phoenix", "dedupe"]);
        match cli.command {
            Command::Dedupe { max_hamming } => assert_eq!(max_hamming, 4),
            other => panic!("expected Dedupe, got {other:?}"),
        }
        let cli = parse(&["phoenix", "dedupe", "--max-hamming", "8"]);
        match cli.command {
            Command::Dedupe { max_hamming } => assert_eq!(max_hamming, 8),
            other => panic!("expected Dedupe, got {other:?}"),
        }
    }

    // ---- synthetic Eagle library fixtures ----

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    /// Builds a small valid Eagle library: one root folder, two tag groups, three items.
    fn fixture_library() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "metadata.json",
            br##"{
              "folders": [
                {"id": "FR00T", "name": "Root", "description": "", "children": [
                  {"id": "FSUBR", "name": "Sub", "description": "", "children": [],
                   "modificationTime": 1, "tags": []}
                ], "modificationTime": 1, "tags": []}
              ],
              "tagsGroups": [
                {"id": "G1", "name": "Characters", "tags": ["cat", "maid"], "color": "#ff0000"},
                {"id": "G2", "name": "Style", "tags": ["landscape"], "color": "#00ff00"}
              ],
              "smartFolders": [],
              "modificationTime": 1,
              "applicationVersion": "1.9.7"
            }"##,
        );
        write_file(
            dir.path(),
            "images/A0001.info/metadata.json",
            br#"{"id":"A0001000000001","name":"cat maid","size":1024,"btime":1,"mtime":2,"ext":"png","folders":["FR00T"],"tags":["cat","maid"],"width":100,"height":80,"star":4}"#,
        );
        write_file(
            dir.path(),
            "images/A0002.info/metadata.json",
            br#"{"id":"A0002000000002","name":"landscape","size":2048,"btime":1,"mtime":3,"ext":"jpg","folders":["FSUBR"],"tags":["landscape"],"width":200,"height":100}"#,
        );
        write_file(
            dir.path(),
            "images/BROKEN.info/metadata.json",
            br#"{ this is not valid json"#,
        );
        // A stray file that must not be treated as an item directory.
        write_file(dir.path(), "images/stray.txt", b"stray");
        dir
    }

    /// Lives as long as the test so the tempdirs are not cleaned up early.
    struct Fixture {
        _library: TempDir,
        _db_dir: TempDir,
        db_path: PathBuf,
    }

    fn adopt_fixture() -> Fixture {
        let library = fixture_library();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let summary = adopt_library(&db_path, library.path(), None).unwrap();
        assert_eq!(summary.parsed_items, 2);
        assert_eq!(summary.skipped_items, 1);
        assert_eq!(summary.upserted_items, 2);
        assert_eq!(summary.folders, 2);
        assert_eq!(summary.tags, 3);
        Fixture {
            _library: library,
            _db_dir: db_dir,
            db_path,
        }
    }

    #[test]
    fn audit_checks_originals_and_counts_beyond_limit() {
        let fixture = adopt_fixture();
        let root = fixture._library.path();
        let layout = phoenix_db::layout::Layout::legacy(&fixture.db_path, Some(root.to_owned()));
        write_file(
            root,
            "images/A0001000000001.info/cat maid_thumbnail.png",
            b"preview",
        );
        write_file(root, "images/A0002000000002.info/old name.jpg", b"original");
        let (_, result) = run_audit(&layout, 1).unwrap();
        assert_eq!(result["checked"], 2);
        assert_eq!(result["missing"], 1);
        assert_eq!(result["issues"][0]["name"], "cat maid");
        write_file(
            &layout.uploads_dir(),
            "A0001000000001.info/cat maid.png",
            b"upload",
        );
        assert_eq!(run_audit(&layout, 1).unwrap().1["missing"], 0);
        let db = PhoenixDb::open(&fixture.db_path).unwrap();
        db.conn()
            .execute(
                "UPDATE items SET eagle_id = '../escape' WHERE name='cat maid'",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE items SET trashed_at_ms = 1 WHERE name='landscape'",
                [],
            )
            .unwrap();
        let (_, result) = run_audit(&layout, 0).unwrap();
        assert_eq!(
            result,
            json!({"checked":1, "missing":0, "unverified":1, "issues":[], "omitted":1})
        );
    }

    // ---- Eagle write-back round trip ----

    /// Everything Eagle understands about each item, read from a database by SQL: eagle id →
    /// (name, ext, size, rating, annotation, url, trashed, tags, folder names).
    #[allow(clippy::type_complexity)]
    fn eagle_view(
        db_path: &Path,
    ) -> BTreeMap<
        String,
        (
            String,
            String,
            i64,
            i64,
            String,
            String,
            bool,
            BTreeSet<String>,
            BTreeSet<String>,
        ),
    > {
        let c = rusqlite::Connection::open(db_path).unwrap();
        let mut stmt = c
            .prepare(
                "SELECT id, eagle_id, name, ext, size_bytes, rating, COALESCE(annotation,''),
                        COALESCE(url,''), trashed_at_ms IS NOT NULL FROM items",
            )
            .unwrap();
        let rows: Vec<_> = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, bool>(8)?,
                ))
            })
            .unwrap()
            .flatten()
            .collect();
        rows.into_iter()
            .map(|(id, eid, name, ext, size, rating, note, url, trashed)| {
                let col = |sql: &str| -> BTreeSet<String> {
                    let mut s = c.prepare(sql).unwrap();
                    s.query_map([id], |r| r.get::<_, String>(0)).unwrap().flatten().collect()
                };
                let tags = col("SELECT t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id = ?1 AND it.suggested = 0");
                let folders = col("SELECT f.name FROM item_folders i JOIN folders f ON f.id = i.folder_id WHERE i.item_id = ?1");
                (eid, (name, ext, size, rating, note, url, trashed, tags, folders))
            })
            .collect()
    }

    #[test]
    fn sync_to_eagle_round_trips_every_field_eagle_understands_after_re_adoption() {
        use phoenix_eagle::sync_back::{GateOptions, SyncOptions, apply};
        let fixture = adopt_fixture();
        let library = fixture._library.path().to_path_buf();
        let data_dir = fixture.db_path.parent().unwrap().to_path_buf();
        // The fixture's folders are named by a short prefix; Eagle names them by the item id.
        for (short, id) in [("A0001", "A0001000000001"), ("A0002", "A0002000000002")] {
            std::fs::rename(
                library.join(format!("images/{short}.info")),
                library.join(format!("images/{id}.info")),
            )
            .unwrap();
        }

        // The scanner's metadata-only fixture needs actual originals for writeback.
        write_file(
            &library,
            "images/A0001000000001.info/cat maid.png",
            &[7; 1024],
        );
        write_file(
            &library,
            "images/A0002000000002.info/landscape.jpg",
            &[8; 2048],
        );
        // Changes made in Suzaku: a rating, a note, a tag added and one removed, a rename, a
        // trashed item, a new folder holding a Suzaku-made item with its file in uploads/.
        {
            let db = PhoenixDb::open(&fixture.db_path).unwrap();
            let c = db.conn();
            c.execute_batch(
                "UPDATE items SET rating = 2, annotation = 'edited here', name = 'cat maid renamed' WHERE id = 1;
                 INSERT INTO tags (name) VALUES ('brand new tag');
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                   SELECT 1, id, 0, 'user', 1 FROM tags WHERE name = 'brand new tag';
                 DELETE FROM item_tags WHERE item_id = 1 AND tag_id = (SELECT id FROM tags WHERE name = 'maid');
                 UPDATE items SET trashed_at_ms = 1800000000000 WHERE id = 2;
                 INSERT INTO folders (id, parent_id, name, sort_order, modified_at_ms) VALUES (50, 1, 'Cosplay Shoot', 5, 1800000000000);
                 INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms, tags_text)
                   VALUES (60, 'MY0000000NEW1', 'made in suzaku', 'png', 'image', 5, 4, 4, 1800000000000, 1800000000000, '');
                 INSERT INTO item_folders (item_id, folder_id, position) VALUES (60, 50, 0);
                 INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                   VALUES (60, 0, 27, 43, 65, 0.46, 0), (60, 1, 1, 2, 3, 0.005, 0);
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                   SELECT 60, id, 0, 'user', 1 FROM tags WHERE name = 'cat';",
            )
            .unwrap();
        }
        let info = data_dir.join("uploads/MY0000000NEW1.info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("made in suzaku.png"), b"hello").unwrap();

        // Import First must leave the local changes available for the outgoing sync.
        let pending = eagle_view(&fixture.db_path);
        let original = snapshot_tree(&library);
        adopt_library(&fixture.db_path, &library, None).unwrap();
        assert_eq!(snapshot_tree(&library), original);
        assert_eq!(eagle_view(&fixture.db_path), pending);

        let mut opts = SyncOptions::new(&data_dir);
        opts.gate = GateOptions::disabled();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let (_, report) = apply(&fixture.db_path, &library, &opts, &mut |_| {}, &cancel).unwrap();
        assert_eq!(
            (report.new_items, report.changed_items),
            (1, 2),
            "{report:?}"
        );

        assert!(report.skipped.is_empty());
        assert_eq!(
            std::fs::read(library.join("images/A0001000000001.info/cat maid renamed.png")).unwrap(),
            [7; 1024]
        );
        // Re-import the library Eagle would now open into a fresh database.
        let db2 = tempfile::tempdir().unwrap();
        let db2_path = db2.path().join("again.db");
        let summary = adopt_library(&db2_path, &library, None).unwrap();
        assert_eq!(summary.parsed_items, 3, "{summary:?}");

        let mut before = eagle_view(&fixture.db_path);
        let after = eagle_view(&db2_path);
        // Eagle's side of a Suzaku-made item: its file size is the file's.
        before.get_mut("MY0000000NEW1").unwrap().2 = 5;
        assert_eq!(
            before.keys().collect::<Vec<_>>(),
            after.keys().collect::<Vec<_>>()
        );
        for (id, expected) in &before {
            assert_eq!(
                &after[id], expected,
                "item {id} differs after the round trip"
            );
        }
        // Spot-check the things the test changed.
        let one = &after["A0001000000001"];
        assert_eq!(
            (one.0.as_str(), one.3, one.4.as_str()),
            ("cat maid renamed", 2, "edited here")
        );
        assert!(one.7.contains("brand new tag") && !one.7.contains("maid"));
        assert!(
            after["A0002000000002"].6,
            "the trashed item is in Eagle's trash"
        );
        assert!(after["MY0000000NEW1"].8.contains("Cosplay Shoot"));
        // The folder tree matches too.
        let folder_names = |p: &Path| -> BTreeSet<String> {
            let c = rusqlite::Connection::open(p).unwrap();
            let mut s = c.prepare("SELECT name FROM folders").unwrap();
            s.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .flatten()
                .collect()
        };
        assert_eq!(folder_names(&fixture.db_path), folder_names(&db2_path));
        // And everything written validates as Eagle 4 data.
        let root_meta: Value =
            serde_json::from_slice(&std::fs::read(library.join("metadata.json")).unwrap()).unwrap();
        // (The fixture's own folder and group ids are short placeholders, not Eagle ids.)
        let problems: Vec<String> = phoenix_eagle::validate::validate_root_metadata(&root_meta)
            .into_iter()
            .filter(|e| !e.contains("`id`"))
            .collect();
        assert!(problems.is_empty(), "{problems:?}");
        // What Suzaku created is complete Eagle 4 data (the fixture's own old item is a
        // minimal hand-made one, so only the new item is held to the full schema).
        let fresh: Value = serde_json::from_slice(
            &std::fs::read(library.join("images/MY0000000NEW1.info/metadata.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            phoenix_eagle::validate::validate_item_metadata(&fresh),
            Vec::<String>::new()
        );
        assert_eq!(fresh["palettes"][0]["ratio"], 46.0);
        assert_eq!(fresh["palettes"][1]["ratio"], 0.5);
        let c = rusqlite::Connection::open(&db2_path).unwrap();
        let mut stmt = c
            .prepare(
                "SELECT p.ratio FROM item_palettes p JOIN items i ON i.id=p.item_id
                                   WHERE i.eagle_id='MY0000000NEW1' ORDER BY p.rank",
            )
            .unwrap();
        let ratios = stmt
            .query_map([], |r| r.get::<_, f32>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(ratios, [0.46, 0.005]);
    }

    // ---- adopt helper ----

    #[test]
    fn adopt_ingests_a_synthetic_eagle_library() {
        let fixture = adopt_fixture();
        let library_path = fixture._library.path().to_path_buf();
        let db_path = &fixture.db_path;
        let db = PhoenixDb::open(db_path).unwrap();
        assert_eq!(db.count_items(false).unwrap(), 2);
        assert_eq!(db.count_items(true).unwrap(), 2);

        let first = db.get_item(ItemId(1)).unwrap().expect("item 1");
        assert_eq!(first.name, "cat maid");
        assert_eq!(first.eagle_id.0, "A0001000000001");
        assert_eq!(first.folders, vec![FolderId(1)]);
        assert_eq!(first.tags.len(), 2);
        assert_eq!(first.rating, 4);

        let folders = db.list_folders().unwrap();
        assert_eq!(folders.len(), 2);
        assert_eq!(folders[0].name, "Root");

        let tags = db.list_tags().unwrap();
        let names: Vec<String> = tags.iter().map(|t| t.name.clone()).collect();
        assert_eq!(names, vec!["cat", "landscape", "maid"]);

        // Re-adopting is idempotent: same item count, upsert replaces rows.
        let mut db = db;
        let summary = adopt_into_db(&mut db, &library_path, None).unwrap();
        assert_eq!(summary.upserted_items, 2);
        assert_eq!(db.count_items(true).unwrap(), 2);
    }

    #[test]
    fn adopt_never_overwrites_a_folder_the_user_or_the_sync_created() {
        let library = fixture_library();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("mixed.db");
        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            let user = |id: u32, name: &str, eagle: Option<&str>| phoenix_core::Folder {
                id: FolderId(id),
                eagle_id: eagle.map(|e| phoenix_core::EagleId(e.to_string())),
                parent_id: None,
                name: name.into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: id == 2,
                item_count: 0,
                unseen_count: 0,
                eagle_extra_json: None,
            };
            // Ids 1 and 2 are exactly the dense ids `flatten_root_metadata` hands out.
            db.upsert_folders_batch(&[
                user(1, "Mine", None),
                user(2, "Created by the live sync", Some("SYNCED0000001")),
            ])
            .unwrap();
        }
        let summary = adopt_library(&db_path, library.path(), None).unwrap();
        assert_eq!(summary.upserted_items, 2);

        let db = PhoenixDb::open(&db_path).unwrap();
        let folders = db.list_folders().unwrap();
        let by_id = |id: u32| folders.iter().find(|f| f.id == FolderId(id)).cloned();
        assert_eq!(by_id(1).expect("user folder kept").name, "Mine");
        let synced = by_id(2).expect("sync folder kept");
        assert_eq!(synced.name, "Created by the live sync");
        assert!(synced.pinned, "its local state survives");
        assert_eq!(
            folders.len(),
            4,
            "the two Eagle folders were added beside them"
        );
        let root = folders
            .iter()
            .find(|f| f.name == "Root")
            .expect("Eagle Root");
        assert!(
            root.id.0 > 2,
            "allocated above the stored ids, got {}",
            root.id.0
        );
        // Item placement follows the stored id, not the flattened position.
        let first = db.get_item(ItemId(1)).unwrap().expect("item 1");
        assert_eq!(first.folders, vec![root.id]);

        // A second adopt matches by Eagle id and changes nothing about ids.
        let mut db = db;
        adopt_into_db(&mut db, library.path(), None).unwrap();
        assert_eq!(db.list_folders().unwrap().len(), 4);
        assert_eq!(
            db.get_item(ItemId(1)).unwrap().unwrap().folders,
            vec![root.id]
        );
    }

    #[test]
    fn adopt_rejects_non_library_directories() {
        let dir = tempfile::tempdir().unwrap();
        let err = adopt_library(&dir.path().join("x.db"), dir.path(), None).unwrap_err();
        assert!(matches!(err, PhoenixError::InvalidInput(_)));
    }

    // ---- adopt from an Eagle NDJSON cache ----

    /// An Eagle NDJSON cache holding the fixture library's two items, plus a whitespace-only
    /// line and a broken line that a bulk import must skip rather than abort on.
    fn fixture_cache_ndjson() -> String {
        [
            r#"{"id":"A0001000000001","name":"cat maid","size":1024,"btime":1,"mtime":2,"ext":"png","folders":["FR00T"],"tags":["cat","maid"],"width":100,"height":80,"star":4}"#,
            "   ",
            r#"{ this is not valid json"#,
            r#"{"id":"A0002000000002","name":"landscape","size":2048,"btime":1,"mtime":3,"ext":"jpg","folders":["FSUBR"],"tags":["landscape"],"width":200,"height":100}"#,
        ]
        .join("\n")
    }

    /// Include every path, its modification time and the exact file contents.
    fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, (std::time::SystemTime, Option<Vec<u8>>)> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, (std::time::SystemTime, Option<Vec<u8>>)>) {
            // On Windows DirEntry caches directory timestamps from the
            // parent listing. Query each path directly after fixture setup.
            out.insert(
                dir.to_owned(),
                (std::fs::metadata(dir).unwrap().modified().unwrap(), None),
            );
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let metadata = std::fs::metadata(&path).unwrap();
                if metadata.is_dir() {
                    walk(&path, out);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    out.insert(path, (metadata.modified().unwrap(), Some(bytes)));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, &mut out);
        out
    }

    #[test]
    fn adopting_an_empty_catalog_with_a_live_window_keeps_tracking_and_search_online() {
        for cached in [false, true] {
            let library = fixture_library();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("shared.db");
            let cache = dir.path().join("cache.txt");
            std::fs::write(&cache, fixture_cache_ndjson()).unwrap();
            let window = PhoenixDb::open(&path).unwrap();
            // Check during the import, before its finalizer can hide a lapse.
            window
                .conn()
                .execute_batch(
                    "CREATE TRIGGER observe_import BEFORE INSERT ON items BEGIN
                   SELECT CASE WHEN (SELECT COUNT(*) FROM sqlite_master WHERE type='trigger'
                     AND name IN ('eagle_dirty_items_update', 'eagle_dirty_tags_insert',
                                  'items_fts_ai', 'items_fts_au', 'items_fts_ad')) != 5
                     THEN RAISE(ABORT, 'triggers missing during shared import') END;
                 END;",
                )
                .unwrap();
            let summary =
                adopt_library(&path, library.path(), cached.then_some(cache.as_path())).unwrap();
            assert_eq!(summary.upserted_items, 2);
            assert_eq!(window.search_fts("landscape", 10).unwrap().len(), 1);
            window
                .conn()
                .execute_batch(
                    "DELETE FROM eagle_dirty; UPDATE items SET name = 'afterwards' WHERE id=1;",
                )
                .unwrap();
            assert_eq!(window.search_fts("afterwards", 10).unwrap(), [ItemId(1)]);
            let id: i64 = window
                .conn()
                .query_row("SELECT item_id FROM eagle_dirty", [], |r| r.get(0))
                .unwrap();
            assert_eq!(id, 1);
        }
    }

    #[test]
    fn failed_fresh_cache_adoption_restores_tracking_and_search_before_reopening() {
        let library = fixture_library();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("failed.db");
        assert!(
            adopt_library(
                &path,
                library.path(),
                Some(&dir.path().join("missing.cache"))
            )
            .is_err()
        );
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "INSERT INTO items(id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
             VALUES (1, 'AFTER', 'afterwards', 'jpg', 'image', 1, 1, '');"
        ).unwrap();
        for sql in [
            "SELECT item_id FROM eagle_dirty",
            "SELECT rowid FROM items_fts WHERE items_fts MATCH 'afterwards'",
        ] {
            assert_eq!(raw.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        }
    }

    #[test]
    fn adopt_with_cache_streams_items_folders_tags_and_fts() {
        let library = fixture_library();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_path = cache_dir.path().join("library-caches/12b77f2f.txt");
        write_file(
            cache_dir.path(),
            "library-caches/12b77f2f.txt",
            fixture_cache_ndjson().as_bytes(),
        );
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("cache.db");

        let before = snapshot_tree(library.path());
        let summary = adopt_library(&db_path, library.path(), Some(&cache_path)).unwrap();

        assert_eq!(summary.scanned_dirs, 3); // two items + the broken line; blank line skipped
        assert_eq!(summary.parsed_items, 2);
        assert_eq!(summary.skipped_items, 1);
        assert_eq!(summary.upserted_items, 2);
        assert_eq!(summary.folders, 2);
        assert_eq!(summary.tags, 3);
        assert_eq!(summary.library, library.path().display().to_string());

        let db = PhoenixDb::open(&db_path).unwrap();
        assert_eq!(db.count_items(true).unwrap(), 2);

        // Items, folder links, tag links and ratings all arrived through the stream.
        let first = db.get_item(ItemId(1)).unwrap().expect("item 1");
        assert_eq!(first.eagle_id.0, "A0001000000001");
        assert_eq!(first.name, "cat maid");
        assert_eq!(first.folders, vec![FolderId(1)]);
        assert_eq!(first.tags.len(), 2);
        assert_eq!(first.rating, 4);
        let second = db.get_item(ItemId(2)).unwrap().expect("item 2");
        assert_eq!(second.eagle_id.0, "A0002000000002");
        assert_eq!(second.folders, vec![FolderId(2)]);

        // FTS was rebuilt after the bulk insert, so search works...
        assert_eq!(db.search_fts("landscape", 10).unwrap(), vec![ItemId(2)]);
        assert_eq!(db.search_fts("cat maid", 10).unwrap(), vec![ItemId(1)]);
        // ...and the three sync triggers are back for later single-row writes.
        let triggers: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'trigger'
                   AND name IN ('items_fts_ai', 'items_fts_ad', 'items_fts_au')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(triggers, 3);

        // The adopted library root is persisted for later exports.
        let stored: String = db
            .conn()
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'library_root'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, library.path().display().to_string());

        // Strictly read-only: not a single file inside the Eagle library changed.
        assert_eq!(snapshot_tree(library.path()), before);
    }

    #[test]
    fn adopt_with_cache_into_populated_db_keeps_ids_and_state() {
        let library = fixture_library();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache_path = cache_dir.path().join("cache.txt");
        write_file(
            cache_dir.path(),
            "cache.txt",
            fixture_cache_ndjson().as_bytes(),
        );
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("populated.db");

        // First import by scanning, then a second adopt from the cache into the same DB.
        assert_eq!(
            adopt_library(&db_path, library.path(), None)
                .unwrap()
                .upserted_items,
            2
        );
        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            let mut first = db.get_item(ItemId(1)).unwrap().unwrap();
            first.favourite = true;
            db.upsert_items_batch(&[first]).unwrap();
        }

        let summary = adopt_library(&db_path, library.path(), Some(&cache_path)).unwrap();
        assert_eq!(summary.upserted_items, 2);

        let db = PhoenixDb::open(&db_path).unwrap();
        // Existing rows keep their ids (a populated DB is not a fresh bulk adopt)...
        assert_eq!(item_ids(&db).unwrap(), vec![ItemId(1), ItemId(2)]);
        // ...their Phoenix-only state survives...
        assert!(db.get_item(ItemId(1)).unwrap().unwrap().favourite);
        // ...and FTS still sees both rows.
        assert_eq!(db.search_fts("landscape", 10).unwrap(), vec![ItemId(2)]);
        assert_eq!(db.search_fts("cat maid", 10).unwrap(), vec![ItemId(1)]);
    }

    mod readoption {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../phoenix-eagle/tests/support/readoption.rs"
        ));
    }

    #[test]
    fn re_adopt_preserves_local_relations() {
        readoption::exercise(|path, root| {
            adopt_library(path, root, None)
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
    }

    #[test]
    fn re_adopt_from_cache_preserves_local_relations() {
        readoption::exercise(|path, root| {
            let cache = path.with_extension("ndjson");
            std::fs::copy(root.join("images/ITEMAAAAAAAA1.info/metadata.json"), &cache).unwrap();
            adopt_library(path, root, Some(&cache))
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
    }

    #[test]
    fn re_adopting_keeps_suzaku_edits_and_never_marks_eagle_changes_as_edits() {
        let library = fixture_library();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("readopt.db");
        adopt_library(&db_path, library.path(), None).unwrap();
        let mask = |db: &PhoenixDb, id: u32| -> i64 {
            db.conn()
                .query_row("SELECT suzaku_edited FROM items WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        {
            let db = PhoenixDb::open(&db_path).unwrap();
            // Item 1: renamed in Suzaku. Item 2: untouched here.
            db.conn()
                .execute("UPDATE items SET name = 'my name' WHERE id = 1", [])
                .unwrap();
            assert_eq!(mask(&db, 1), 1);
            assert_eq!(mask(&db, 2), 0);
        }
        // Eagle changes both names and item 2's star rating, then the library is adopted again.
        write_file(
            library.path(),
            "images/A0001.info/metadata.json",
            br#"{"id":"A0001000000001","name":"eagle rename one","size":1024,"btime":1,"mtime":2,"ext":"png","folders":["FR00T"],"tags":["cat","maid"],"width":100,"height":80,"star":4}"#,
        );
        write_file(
            library.path(),
            "images/A0002.info/metadata.json",
            br#"{"id":"A0002000000002","name":"eagle rename two","size":2048,"btime":1,"mtime":3,"ext":"jpg","folders":["FSUBR"],"tags":["landscape"],"width":200,"height":100,"star":5}"#,
        );
        adopt_library(&db_path, library.path(), None).unwrap();
        let db = PhoenixDb::open(&db_path).unwrap();
        let one = db.get_item(ItemId(1)).unwrap().unwrap();
        let two = db.get_item(ItemId(2)).unwrap().unwrap();
        assert_eq!(one.name, "my name", "a field edited in Suzaku wins");
        assert_eq!(mask(&db, 1), 1, "and only that field stays marked");
        assert_eq!(two.name, "eagle rename two");
        assert_eq!(two.rating, 5);
        assert_eq!(
            mask(&db, 2),
            0,
            "Eagle's changes are not Suzaku edits: the fields keep following Eagle"
        );
        // So a later Eagle change still lands.
        write_file(
            library.path(),
            "images/A0002.info/metadata.json",
            br#"{"id":"A0002000000002","name":"eagle rename three","size":2048,"btime":1,"mtime":3,"ext":"jpg","folders":["FSUBR"],"tags":["landscape"],"width":200,"height":100,"star":5}"#,
        );
        adopt_library(&db_path, library.path(), None).unwrap();
        let db = PhoenixDb::open(&db_path).unwrap();
        assert_eq!(
            db.get_item(ItemId(2)).unwrap().unwrap().name,
            "eagle rename three"
        );
    }

    /// Minimal item row for seeding a DB without going through Eagle adoption.
    fn seed_item(id: u32, eagle_id: &str, name: &str) -> Item {
        Item {
            id: ItemId(id),
            eagle_id: phoenix_core::EagleId(eagle_id.into()),
            name: name.into(),
            ext: "jpg".into(),
            kind: MediaKind::Image,
            size_bytes: 10,
            width: 1,
            height: 1,
            duration_ms: None,
            created_at_ms: 1,
            modified_at_ms: 1,
            rating: 0,
            content_rating: ContentRating::Unrated,
            favourite: false,
            seen: false,
            trashed_at_ms: None,
            url: None,
            annotation: None,
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders: Vec::new(),
            tags: Vec::new(),
            palettes: Vec::new(),
            eagle_extra_json: None,
        }
    }

    #[test]
    fn adopt_into_populated_db_keeps_ids_and_phoenix_only_fields() {
        let fixture = adopt_fixture();
        let library_path = fixture._library.path().to_path_buf();
        let db_path = fixture.db_path.clone();

        // A DB that has been in use: Phoenix-only state on an adopted item plus an
        // unrelated row with a high id, as after earlier imports and trash purges.
        let mut db = PhoenixDb::open(&db_path).unwrap();
        let mut items = load_all_items(&db).unwrap();
        let suggested_tag = db
            .list_tags()
            .unwrap()
            .into_iter()
            .find(|tag| tag.name == "landscape")
            .unwrap()
            .id;
        let first = items.iter_mut().find(|item| item.id == ItemId(1)).unwrap();
        let first_eagle_id = first.eagle_id.0.clone();
        first.favourite = true;
        first.seen = true;
        first.content_rating = ContentRating::Explicit;
        first.blake3_hash = Some([9u8; 32]);
        first.phash = Some(0xABCD);
        first.thumbhash = Some(vec![1, 2, 3]);
        first.tags.push(TagAssignment {
            tag_id: suggested_tag,
            suggested: true,
            provenance: Provenance {
                source: "ai:suggest-v1".into(),
                updated_at_ms: 5,
                confidence_bps: Some(9_000),
            },
        });
        db.upsert_items_batch(&items).unwrap();
        db.upsert_items_batch(&[seed_item(10, "UNRELATED0001", "unrelated")])
            .unwrap();
        drop(db);

        // A later adopt sees one item the DB has never held.
        write_file(
            &library_path,
            "images/C0003.info/metadata.json",
            br#"{"id":"C0003000000003","name":"new","size":4,"btime":1,"mtime":9,"ext":"gif","folders":[],"tags":[]}"#,
        );
        let summary = adopt_library(&db_path, &library_path, None).unwrap();
        assert_eq!(summary.upserted_items, 3);

        let db = PhoenixDb::open(&db_path).unwrap();
        // Existing ids (including the unrelated 10) are kept; the new item is 11.
        assert_eq!(
            item_ids(&db).unwrap(),
            vec![ItemId(1), ItemId(2), ItemId(10), ItemId(11)]
        );

        let first = db.get_item(ItemId(1)).unwrap().unwrap();
        assert_eq!(first.eagle_id.0, first_eagle_id);
        assert!(first.favourite);
        assert!(first.seen);
        assert_eq!(first.content_rating, ContentRating::Explicit);
        assert_eq!(first.blake3_hash, Some([9u8; 32]));
        assert_eq!(first.phash, Some(0xABCD));
        assert_eq!(first.thumbhash, Some(vec![1, 2, 3]));
        let suggestion = first
            .tags
            .iter()
            .find(|tag| tag.tag_id == suggested_tag)
            .expect("pending AI suggestion survives re-adoption");
        assert!(suggestion.suggested);
        assert_eq!(suggestion.provenance.source, "ai:suggest-v1");

        assert_eq!(db.get_item(ItemId(10)).unwrap().unwrap().name, "unrelated");
        let new = db.get_item(ItemId(11)).unwrap().unwrap();
        assert_eq!(new.eagle_id.0, "C0003000000003");
        assert_eq!(db.count_items(true).unwrap(), 4);
    }

    #[test]
    fn adopt_allocates_new_ids_above_max_and_never_rewrites_other_libraries() {
        let fixture = adopt_fixture();
        let db_path = fixture.db_path.clone();

        // A different library whose Eagle ids collide with nothing in the DB.
        let other = fixture_library();
        write_file(
            other.path(),
            "images/A0001.info/metadata.json",
            br#"{"id":"DIFFERENT0001","name":"other cat","size":1,"btime":1,"mtime":1,"ext":"png","folders":["FR00T"],"tags":["cat"]}"#,
        );
        // Keep only one item in the other library so the id arithmetic is explicit.
        std::fs::remove_dir_all(other.path().join("images/A0002.info")).unwrap();
        std::fs::remove_dir_all(other.path().join("images/BROKEN.info")).unwrap();

        // Leave a gap: purge item 1 so only id 2 remains (max id 2).
        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            let mut trash = db.get_item(ItemId(1)).unwrap().unwrap();
            trash.trashed_at_ms = Some(1);
            db.upsert_items_batch(&[trash]).unwrap();
            assert_eq!(db.purge_expired_trash(2).unwrap(), 1);
        }

        adopt_library(&db_path, other.path(), None).unwrap();

        let db = PhoenixDb::open(&db_path).unwrap();
        // The purged id 1 is not reused; the new item takes max(id) + 1 = 3.
        assert_eq!(item_ids(&db).unwrap(), vec![ItemId(2), ItemId(3)]);
        assert_eq!(
            db.get_item(ItemId(2)).unwrap().unwrap().eagle_id.0,
            "A0002000000002"
        );
        assert_eq!(
            db.get_item(ItemId(3)).unwrap().unwrap().eagle_id.0,
            "DIFFERENT0001"
        );
    }

    // ---- export helper ----

    #[test]
    fn export_uses_the_eagle_exporter_with_tag_names_and_folder_ids() {
        let fixture = adopt_fixture();
        let library = fixture._library.path().to_path_buf();
        // Real Eagle libraries name the item directory after the Eagle id; give the two
        // adopted items their asset directories so the copy can replicate media.
        write_file(
            &library,
            "images/A0001000000001.info/metadata.json",
            br#"{"id":"A0001000000001","name":"cat maid","size":1024,"btime":1,"mtime":2,"ext":"png","folders":["FR00T"],"tags":["cat","maid"],"width":100,"height":80,"star":4}"#,
        );
        write_file(
            &library,
            "images/A0001000000001.info/cat maid.png",
            b"png-bytes",
        );
        write_file(
            &library,
            "images/A0002000000002.info/metadata.json",
            br#"{"id":"A0002000000002","name":"landscape","size":2048,"btime":1,"mtime":3,"ext":"jpg","folders":["FSUBR"],"tags":["landscape"],"width":200,"height":100}"#,
        );
        write_file(
            &library,
            "images/A0002000000002.info/landscape.jpg",
            b"jpg-bytes",
        );

        let out_dir = tempfile::tempdir().unwrap();
        let dest = out_dir.path().join("exported");

        let machine = run_export(
            &fixture.db_path,
            &dest,
            ExportMode::NewFolderCopy,
            Some(&library),
        )
        .unwrap();
        assert_eq!(machine["items"], 2);
        assert_eq!(machine["folders"], 2);
        assert_eq!(machine["written"], 2);

        let root = parse_root_metadata_file(&dest.join("metadata.json")).unwrap();
        assert_eq!(root.folders.len(), 1);
        assert_eq!(root.folders[0].name, "Root");
        assert_eq!(root.folders[0].children[0].name, "Sub");

        // Tag ids and dense folder ids were resolved back to their Eagle names/ids.
        let meta = parse_item_metadata_bytes(
            &std::fs::read(dest.join("images/A0001000000001.info/metadata.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta.name, "cat maid");
        let mut tags = meta.tags.clone();
        tags.sort();
        assert_eq!(tags, vec!["cat", "maid"]);
        assert_eq!(meta.folders, vec!["FR00T"]);
        assert_eq!(meta.star, Some(4));

        // `--source` supplied the media, so the new folder holds the assets too.
        assert_eq!(
            std::fs::read(dest.join("images/A0001000000001.info/cat maid.png")).unwrap(),
            b"png-bytes"
        );
        assert_eq!(
            std::fs::read(dest.join("images/A0002000000002.info/landscape.jpg")).unwrap(),
            b"jpg-bytes"
        );
    }

    #[test]
    fn export_refuses_the_adopted_library_its_descendants_and_managed_copies() {
        let fixture = adopt_fixture();
        let root = fixture._library.path();
        let original = std::fs::read(root.join("metadata.json")).unwrap();
        let managed = tempfile::tempdir().unwrap();
        phoenix_db::layout::write_manifest(managed.path(), "adopt").unwrap();
        let destinations = vec![
            root.to_owned(),
            root.join("images/child/leaf"),
            managed.path().to_owned(),
        ];
        #[cfg(unix)]
        let destinations = {
            let link = fixture._db_dir.path().join("alias");
            std::os::unix::fs::symlink(root, &link).unwrap();
            let mut destinations = destinations;
            destinations.push(link.join("new"));
            destinations
        };
        for dest in destinations {
            for mode in [
                ExportMode::InPlaceWithBackup,
                ExportMode::NewFolderCopy,
                ExportMode::NewFolderHardlink,
            ] {
                let error = run_export(&fixture.db_path, &dest, mode, None).unwrap_err();
                assert!(error.to_string().contains("sync-to-eagle"), "{error}");
            }
        }
        assert_eq!(std::fs::read(root.join("metadata.json")).unwrap(), original);
        assert!(!managed.path().join("metadata.json").exists());
        assert!(!root.join("images/child").exists());
    }

    #[test]
    #[cfg(unix)]
    fn a_separate_export_cannot_replace_original_metadata_via_a_linked_images_tree() {
        let fixture = adopt_fixture();
        let root = fixture._library.path();
        let out = tempfile::tempdir().unwrap();
        let before = std::fs::read_dir(root.join("images")).unwrap().count();
        std::os::unix::fs::symlink(root.join("images"), out.path().join("images")).unwrap();
        assert!(
            run_export(
                &fixture.db_path,
                out.path(),
                ExportMode::InPlaceWithBackup,
                None
            )
            .is_err()
        );
        assert!(!out.path().join("metadata.json").exists());
        assert_eq!(
            std::fs::read_dir(root.join("images")).unwrap().count(),
            before
        );
    }

    #[test]
    fn in_place_export_preserves_root_tag_groups_and_smart_folders() {
        let fixture = adopt_fixture();
        let standalone = fixture_library();
        let library = standalone.path().to_path_buf();
        let before = parse_root_metadata_file(&library.join("metadata.json")).unwrap();
        assert_eq!(before.tags_groups.len(), 2);

        // In-place export defaults its source (and therefore its preserved root
        // metadata) to the destination library.
        run_export(
            &fixture.db_path,
            &library,
            ExportMode::InPlaceWithBackup,
            None,
        )
        .unwrap();

        let after = parse_root_metadata_file(&library.join("metadata.json")).unwrap();
        assert_eq!(after.tags_groups, before.tags_groups);
        assert_eq!(after.smart_folders, before.smart_folders);
        assert_eq!(after.application_version, before.application_version);
        // The original file is backed up before being replaced.
        assert!(std::fs::read_dir(&library).unwrap().flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("metadata.json.phoenix-backup-")
        }));
    }

    #[test]
    fn adopt_imports_eagle_smart_folders_once_and_reports_untranslated_rules() {
        let library = fixture_library();
        let meta_path = library.path().join("metadata.json");
        let mut meta: Value = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        meta["smartFolders"] = json!([{
            "id": "SFROOT",
            "name": "Root cats",
            "conditions": [{"match": "AND", "boolean": "TRUE", "rules": [
                {"property": "folders", "method": "union", "value": ["FR00T"]},
                {"property": "tags", "method": "union", "value": ["cat"]},
                {"property": "camera", "method": "contain", "value": "Sony"},
                {"property": "flash", "method": "equal", "value": "fired"}
            ]}],
            "children": [{
                "id": "SFKID",
                "name": "Big",
                "conditions": [{"rules": [{"property": "width", "method": ">=", "value": [150]}]}],
                "children": []
            }]
        }]);
        std::fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");

        let first = adopt_library(&db_path, library.path(), None).unwrap();
        assert_eq!(
            (first.smart_folders.added, first.smart_folders.updated),
            (2, 0)
        );
        assert_eq!(first.smart_folders.issues.len(), 1);
        assert_eq!(first.smart_folders.issues[0].rule, "flash equal \"fired\"");
        let report = smart_folder_report(&first.smart_folders);
        assert!(
            report.contains("2 added") && report.contains("flash equal"),
            "{report}"
        );

        let stored = || -> Vec<Value> {
            let db = PhoenixDb::open(&db_path).unwrap();
            let raw: String = db
                .conn()
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [phoenix_eagle::smart_folders::PRESETS_META_KEY],
                    |r| r.get(0),
                )
                .unwrap();
            serde_json::from_str::<Value>(&raw)
                .unwrap()
                .as_array()
                .unwrap()
                .clone()
        };
        let presets = stored();
        let names: Vec<&str> = presets
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "Top Rated (4★+)",
                "Unseen Videos",
                "Portraits",
                "Root cats",
                "Root cats / Big"
            ]
        );
        // The folder rule points at the stored row of Eagle folder FR00T.
        let root_row: u32 = PhoenixDb::open(&db_path)
            .unwrap()
            .conn()
            .query_row("SELECT id FROM folders WHERE eagle_id = 'FR00T'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(presets[3]["extra"]["folders"], json!([root_row]));

        // Re-adopting the unchanged library writes no duplicate and reports nothing new.
        let again = adopt_library(&db_path, library.path(), None).unwrap();
        assert_eq!(again.smart_folders, Default::default());
        assert_eq!(smart_folder_report(&again.smart_folders), "");
        assert_eq!(stored().len(), 5);
    }

    // ---- query helper ----

    #[test]
    fn query_dsl_parses_structural_tokens() {
        let mut tags = HashMap::new();
        tags.insert("cat".to_string(), TagId(1));
        tags.insert("maid".to_string(), TagId(2));
        let mut folders = HashMap::new();
        folders.insert("Root".to_string(), FolderId(3));

        let query = parse_query_dsl(
            "tag:cat -tag:maid folder:Root ext:PNG kind:video rating:>=3 fav:true unseen:false sort:name",
            &tags,
            &folders,
        )
        .unwrap();
        assert_eq!(
            query.filter.tags,
            vec![TagPredicate::Has(TagId(1)), TagPredicate::Not(TagId(2))]
        );
        assert_eq!(query.filter.folder_id, Some(FolderId(3)));
        assert_eq!(query.filter.extensions, vec!["png"]);
        assert_eq!(query.filter.kinds, vec![MediaKind::Video]);
        assert_eq!(query.filter.min_rating, Some(3));
        assert!(query.filter.favourite_only);
        assert!(!query.filter.unseen_only);
        assert_eq!(query.sort_key, SortKey::Name);
        assert_eq!(query.sort_dir, SortDir::Asc);
        assert_eq!(query.filter.text_query, None);

        let free: Query = parse_query_dsl("白猫 メイドさん", &tags, &folders).unwrap();
        assert_eq!(free.filter.text_query.as_deref(), Some("白猫 メイドさん"));
    }

    #[test]
    fn query_dsl_rejects_unknown_tags_and_bad_values() {
        let tags = HashMap::new();
        let folders = HashMap::new();
        assert!(matches!(
            parse_query_dsl("tag:nope", &tags, &folders),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_query_dsl("rating:9", &tags, &folders),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_query_dsl("kind:audio", &tags, &folders),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_query_dsl("sort:bogus", &tags, &folders),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_query_dsl("folder:", &tags, &folders),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn query_returns_matching_items_from_the_index() {
        let fixture = adopt_fixture();
        let db_path = &fixture.db_path;

        // Tag + rating filter.
        let result = run_query(db_path, "tag:cat", 10).unwrap();
        assert_eq!(result["total"], 1);
        let items = result["items"].as_array().unwrap();
        assert_eq!(items[0]["name"], "cat maid");

        // Free text through FTS.
        let result = run_query(db_path, "landscape", 10).unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["items"][0]["name"], "landscape");

        // Quoted free text: quotes group, they are not searched for.
        let result = run_query(db_path, "\"cat maid\"", 10).unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["items"][0]["name"], "cat maid");

        // No match.
        let result = run_query(db_path, "tag:landscape ext:png", 10).unwrap();
        assert_eq!(result["total"], 0);
    }

    #[test]
    fn query_applies_upper_rating_bounds_unsorted_and_hash_tags() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("dsl.db");
        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            db.upsert_folders_batch(&[phoenix_core::Folder {
                id: FolderId(1),
                eagle_id: None,
                parent_id: None,
                name: "Sets".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                item_count: 0,
                unseen_count: 0,
                eagle_extra_json: None,
            }])
            .unwrap();
            let mut items = Vec::new();
            for (id, rating) in [(1u32, 1u8), (2, 3), (3, 5)] {
                let mut item = seed_item(id, &format!("DSL00000000{id}"), &format!("pic{id}"));
                item.rating = rating;
                item.created_at_ms = i64::from(id);
                items.push(item);
            }
            items[2].folders = vec![FolderId(1)];
            db.upsert_items_batch(&items).unwrap();
        }
        let ids = |expr: &str| -> Vec<u64> {
            let mut out: Vec<u64> = run_query(&db_path, expr, 10).unwrap()["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_u64().unwrap())
                .collect();
            out.sort_unstable();
            out
        };
        assert_eq!(ids("rating:<=3"), vec![1, 2]);
        assert_eq!(ids("rating:>=2 rating:<4"), vec![2]);
        assert_eq!(ids("rating:=5"), vec![3]);
        assert_eq!(ids("is:unsorted"), vec![1, 2]);
        assert_eq!(ids("is:unsorted rating:>1"), vec![2]);
        assert_eq!(run_query(&db_path, "rating:<=3", 10).unwrap()["total"], 2);
        assert!(run_query(&db_path, "is:bogus", 10).is_err());
    }

    #[test]
    fn query_preserves_the_index_sort_order() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("sort.db");
        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            let mut zebra = seed_item(1, "SORT000000001", "Zebra");
            zebra.created_at_ms = 100;
            zebra.modified_at_ms = 100;
            let mut alpha = seed_item(2, "SORT000000002", "Alpha");
            alpha.created_at_ms = 200;
            alpha.modified_at_ms = 200;
            db.upsert_items_batch(&[zebra, alpha]).unwrap();
        }

        // Alphabetical: id 2 ("Alpha") must come first even though its id is larger.
        let by_name = run_query(&db_path, "sort:name", 10).unwrap();
        let names: Vec<&str> = by_name["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Alpha", "Zebra"]);

        // Default (newest first): the newer item wins, again against ascending ids.
        let newest = run_query(&db_path, "sort:newest", 10).unwrap();
        let ids: Vec<u64> = newest["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![2, 1]);
    }

    #[test]
    fn load_all_items_reads_ids_instead_of_assuming_dense_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("gaps.db");
        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            let mut purged = seed_item(1, "GAP0000000001", "purged");
            purged.trashed_at_ms = Some(1);
            db.upsert_items_batch(&[
                purged,
                seed_item(2, "GAP0000000002", "two"),
                seed_item(3, "GAP0000000003", "three"),
            ])
            .unwrap();
            assert_eq!(db.purge_expired_trash(2).unwrap(), 1);
            assert_eq!(db.count_items(true).unwrap(), 2);
        }

        // Two rows left, but ids 1..=2 would silently drop item 3.
        let db = PhoenixDb::open(&db_path).unwrap();
        let ids: Vec<u32> = load_all_items(&db)
            .unwrap()
            .iter()
            .map(|item| item.id.0)
            .collect();
        assert_eq!(ids, vec![2, 3]);
        drop(db);

        // Query and dedupe see the surviving high-id row too.
        assert_eq!(run_query(&db_path, "sort:name", 10).unwrap()["total"], 2);
        assert_eq!(run_dedupe(&db_path, 4).unwrap()["items_scanned"], 2);
    }

    // ---- dedupe helper ----

    #[test]
    fn dedupe_finds_exact_and_near_duplicate_clusters() {
        let fixture = adopt_fixture();
        let db_path = &fixture.db_path;
        let mut db = PhoenixDb::open(db_path).unwrap();
        let mut items = load_all_items(&db).unwrap();
        items[0].blake3_hash = Some([7u8; 32]);
        items[0].phash = Some(0xFF00_0000_0000_0000);
        items[1].blake3_hash = Some([7u8; 32]); // same content as item 0
        items[1].phash = Some(0xFE00_0000_0000_0000); // differs by 1 bit
        db.upsert_items_batch(&items).unwrap();
        // Release the connection before the CLI reopens the database.
        drop(db);

        let result = run_dedupe(db_path, 4).unwrap();
        assert_eq!(result["items_scanned"], 2);
        let exact = result["exact_clusters"].as_array().unwrap();
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0]["count"], 2);

        let near = result["near_clusters"].as_array().unwrap();
        assert_eq!(near.len(), 1);
        assert_eq!(near[0]["count"], 2);
        // The representative has no distance field; its member reports +1 bit.
        assert_eq!(near[0]["members"][0]["name"], "cat maid");
        assert_eq!(near[0]["members"][1]["distance"], 1);
    }

    #[test]
    fn dedupe_reports_no_clusters_for_distinct_items() {
        let fixture = adopt_fixture();
        let result = run_dedupe(&fixture.db_path, 4).unwrap();
        assert_eq!(result["exact_clusters"].as_array().unwrap().len(), 0);
        assert_eq!(result["near_clusters"].as_array().unwrap().len(), 0);
    }

    // ---- status / pair helpers ----

    #[test]
    fn status_reads_local_db_counts() {
        let fixture = adopt_fixture();
        let machine = run_status_local(&fixture.db_path).unwrap();
        assert_eq!(machine["items"], 2);
        assert_eq!(machine["folders"], 2);
        assert_eq!(machine["tags"], 3);
        assert_eq!(machine["ok"], true);
    }

    #[test]
    fn pair_mints_a_ticket_that_roundtrips_through_its_uri() {
        let machine = run_pair("phoenix-cli", None).unwrap();
        let uri = machine["uri"].as_str().unwrap();
        assert!(uri.starts_with("phoenix-pair://"));
        let ticket = decode_pairing_uri(uri).unwrap();
        assert_eq!(ticket.version, 1);
        assert_eq!(ticket.daemon_node_id, "phoenix-cli");
        assert!(ticket.expires_at_ms > now_ms());
        assert!(
            machine["qr_payload"]
                .as_str()
                .unwrap()
                .starts_with("phoenix-pair-b64://")
        );
        assert_eq!(machine["mode"], "local-offline");
        assert!(machine["persisted"].is_null());
    }

    #[test]
    fn pair_advertises_the_requested_node_id_and_persists_the_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let ticket_path = dir.path().join("nested/ticket.json");

        let machine = run_pair("daemon-node-7", Some(&ticket_path)).unwrap();
        assert_eq!(machine["daemon_node_id"], "daemon-node-7");
        assert_eq!(
            machine["persisted"].as_str().unwrap(),
            ticket_path.display().to_string()
        );

        // The persisted JSON holds the same single-use ticket as the printed URI.
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&ticket_path).unwrap()).unwrap();
        let uri_ticket = decode_pairing_uri(machine["uri"].as_str().unwrap()).unwrap();
        assert_eq!(persisted["daemon_node_id"], "daemon-node-7");
        assert_eq!(persisted["challenge_token"], uri_ticket.challenge_token);
        assert_eq!(persisted["expires_at_ms"], uri_ticket.expires_at_ms);
        assert_eq!(persisted["version"], 1);

        // A pairing challenge is a secret until redeemed: owner-only permissions.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&ticket_path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "ticket file must be owner-only");
        }
        // No temp file is left behind by the atomic write.
        assert!(
            std::fs::read_dir(ticket_path.parent().unwrap())
                .unwrap()
                .flatten()
                .all(|e| !phoenix_core::atomic_fs::is_temp_name(&e.file_name().to_string_lossy()))
        );
    }

    #[test]
    fn cli_query_accepts_leading_hyphen_expressions_while_preserving_flags_and_help() {
        let parsed = Cli::try_parse_from(["suzaku", "query", "-has:gps"]).expect("parse -has:gps");
        assert!(matches!(
            parsed.command,
            Command::Query { ref expr, limit: 100 } if expr == "-has:gps"
        ));

        let with_limit = Cli::try_parse_from(["suzaku", "query", "-has:gps", "--limit", "25"])
            .expect("parse -has:gps with --limit");
        assert!(matches!(
            with_limit.command,
            Command::Query { ref expr, limit: 25 } if expr == "-has:gps"
        ));

        let help = Cli::try_parse_from(["suzaku", "query", "--help"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn cli_query_expands_hierarchical_tags_and_supports_exact_tag() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            let lighting =
                phoenix_db::manage::create_tag(db.conn(), "lighting", None, None).unwrap();
            let studio =
                phoenix_db::manage::create_tag(db.conn(), "studio", None, Some(lighting.id))
                    .unwrap();
            let rim =
                phoenix_db::manage::create_tag(db.conn(), "rim", None, Some(studio.id)).unwrap();
            let other = phoenix_db::manage::create_tag(db.conn(), "other", None, None).unwrap();

            for (id, name, tid) in [
                (1u32, "direct_light", lighting.id),
                (2u32, "deep_rim", rim.id),
                (3u32, "unrelated", other.id),
            ] {
                db.conn()
                    .execute(
                        "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                         VALUES (?1, ?2, ?3, 'png', 'image', ?1, ?1)",
                        rusqlite::params![id, format!("CLITAG{id:06}"), name],
                    )
                    .unwrap();
                db.assign_tag(
                    ItemId(id),
                    &phoenix_core::TagAssignment {
                        tag_id: tid,
                        suggested: false,
                        provenance: phoenix_core::Provenance {
                            source: "user".into(),
                            updated_at_ms: 1,
                            confidence_bps: None,
                        },
                    },
                )
                .unwrap();
            }
        }

        let ids_of = |v: &Value| -> Vec<u64> {
            let mut ids: Vec<u64> = v["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["id"].as_u64().unwrap())
                .collect();
            ids.sort_unstable();
            ids
        };

        let parent = run_query(&db_path, "tag:lighting", 50).unwrap();
        assert_eq!(ids_of(&parent), vec![1, 2]);

        let mid = run_query(&db_path, "#studio", 50).unwrap();
        assert_eq!(ids_of(&mid), vec![2]);

        let exact = run_query(&db_path, "exact_tag:lighting", 50).unwrap();
        assert_eq!(ids_of(&exact), vec![1]);

        let neg = run_query(&db_path, "-tag:lighting", 50).unwrap();
        assert_eq!(ids_of(&neg), vec![3]);

        let neg_exact = run_query(&db_path, "-exact_tag:lighting", 50).unwrap();
        assert_eq!(ids_of(&neg_exact), vec![2, 3]);
    }

    #[test]
    fn cli_excludes_locked_folders_by_default_and_respects_include_locked_flag() {
        let cli_default = parse(&["suzaku", "query", "sort:newest"]);
        assert!(!cli_default.include_locked);
        let cli_global = parse(&["suzaku", "--include-locked", "query", "sort:newest"]);
        assert!(cli_global.include_locked);
        let cli_trailing = parse(&["suzaku", "query", "sort:newest", "--include-locked"]);
        assert!(cli_trailing.include_locked);
        let cli_status = parse(&["suzaku", "status", "--include-locked"]);
        assert!(cli_status.include_locked);

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("locked.db");
        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            let folder = |id: u32, parent: Option<u32>, name: &str| phoenix_core::Folder {
                id: FolderId(id),
                eagle_id: None,
                parent_id: parent.map(FolderId),
                name: name.into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 1,
                sort_order: id as i32,
                cover_item_id: None,
                pinned: false,
                item_count: 0,
                unseen_count: 0,
                eagle_extra_json: None,
            };
            let mut vault = folder(2, None, "Vault");
            vault.eagle_extra_json = Some(r#"{"password":"secret"}"#.into());
            db.upsert_folders_batch(&[
                folder(1, None, "Public"),
                vault,
                folder(3, Some(2), "VaultChild"),
            ])
            .unwrap();

            let public_tag = phoenix_db::manage::create_tag(db.conn(), "public_tag", None, None)
                .unwrap()
                .id;
            let secret_tag = phoenix_db::manage::create_tag(db.conn(), "secret_tag", None, None)
                .unwrap()
                .id;

            let mut pub_item = seed_item(1, "PUB0000000001", "sunshine panorama");
            pub_item.folders = vec![FolderId(1)];
            pub_item.width = 4000;
            pub_item.height = 1000;
            pub_item.blake3_hash = Some([0xAA; 32]);
            pub_item.tags = vec![TagAssignment {
                tag_id: public_tag,
                suggested: false,
                provenance: Provenance {
                    source: "user".into(),
                    updated_at_ms: 1,
                    confidence_bps: None,
                },
            }];

            let mut vault_item = seed_item(2, "VLT0000000002", "vault direct");
            vault_item.folders = vec![FolderId(2)];
            vault_item.width = 3000;
            vault_item.height = 1000;
            vault_item.blake3_hash = Some([0xAA; 32]);
            vault_item.tags = vec![TagAssignment {
                tag_id: secret_tag,
                suggested: false,
                provenance: Provenance {
                    source: "user".into(),
                    updated_at_ms: 1,
                    confidence_bps: None,
                },
            }];

            let mut nested_item = seed_item(3, "VLT0000000003", "vault child");
            nested_item.folders = vec![FolderId(3)];
            nested_item.width = 2000;
            nested_item.height = 1000;

            let mut multi_item = seed_item(4, "MLT0000000004", "shared and vault");
            multi_item.folders = vec![FolderId(1), FolderId(2)];
            multi_item.width = 1920;
            multi_item.height = 1080;

            db.upsert_items_batch(&[pub_item, vault_item, nested_item, multi_item])
                .unwrap();
        }

        // Default status excludes Vault, VaultChild, their items (including multi-folder item 4),
        // and vault-only tag `secret_tag`.
        let status_default = run_status_local_with_locked(&db_path, false).unwrap();
        assert_eq!(status_default["items"], 1);
        assert_eq!(status_default["folders"], 1);
        assert_eq!(status_default["tags"], 1);

        let status_all = run_status_local_with_locked(&db_path, true).unwrap();
        assert_eq!(status_all["items"], 4);
        assert_eq!(status_all["folders"], 3);
        assert_eq!(status_all["tags"], 2);

        // Default query excludes locked items, locked folder names, and vault-only tags.
        let q_default = run_query_with_locked(&db_path, "sort:newest", 50, false).unwrap();
        assert_eq!(q_default["total"], 1);
        assert_eq!(q_default["items"][0]["id"], 1);
        assert!(run_query_with_locked(&db_path, "folder:Vault", 50, false).is_err());
        assert!(run_query_with_locked(&db_path, "tag:secret_tag", 50, false).is_err());

        // `shape:panoramic` works via `shape_matches` and respects locked exclusion.
        let q_pano_default = run_query_with_locked(&db_path, "shape:panoramic", 50, false).unwrap();
        assert_eq!(q_pano_default["total"], 1);
        assert_eq!(q_pano_default["items"][0]["id"], 1);

        let q_pano_all = run_query_with_locked(&db_path, "shape:pano", 50, true).unwrap();
        assert_eq!(q_pano_all["total"], 3);

        // With `--include-locked`, all 4 items and `folder:Vault` / `tag:secret_tag` are visible.
        let q_all = run_query_with_locked(&db_path, "sort:newest", 50, true).unwrap();
        assert_eq!(q_all["total"], 4);
        let q_vault = run_query_with_locked(&db_path, "folder:Vault", 50, true).unwrap();
        assert_eq!(q_vault["total"], 2); // direct members 2 and 4
        let q_secret = run_query_with_locked(&db_path, "tag:secret_tag", 50, true).unwrap();
        assert_eq!(q_secret["total"], 1);

        // Default dedupe never pairs a public item with a locked duplicate.
        let dedupe_default = run_dedupe_with_locked(&db_path, 4, false).unwrap();
        assert_eq!(dedupe_default["items_scanned"], 1);
        assert_eq!(
            dedupe_default["exact_clusters"].as_array().unwrap().len(),
            0
        );

        let dedupe_all = run_dedupe_with_locked(&db_path, 4, true).unwrap();
        assert_eq!(dedupe_all["items_scanned"], 4);
        assert_eq!(dedupe_all["exact_clusters"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn cli_hides_zero_direct_item_vault_only_parent_container_tags() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("vault-parent-tags.db");
        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            let make_folder = |id: u32, name: &str, extra: Option<&str>| phoenix_core::Folder {
                id: FolderId(id),
                eagle_id: None,
                parent_id: None,
                name: name.into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 1,
                sort_order: id as i32,
                cover_item_id: None,
                pinned: false,
                item_count: 0,
                unseen_count: 0,
                eagle_extra_json: extra.map(str::to_string),
            };
            db.upsert_folders_batch(&[
                make_folder(1, "Public", None),
                make_folder(2, "Vault", Some(r#"{"password":"secret"}"#)),
            ])
            .unwrap();

            // 0-direct-item grandparent & parent whose ONLY leaf child is on a locked vault item.
            let vault_grandparent =
                phoenix_db::manage::create_tag(db.conn(), "VaultGrandparent", None, None)
                    .unwrap()
                    .id;
            let vault_parent = phoenix_db::manage::create_tag(
                db.conn(),
                "VaultParent",
                None,
                Some(vault_grandparent),
            )
            .unwrap()
            .id;
            let vault_child =
                phoenix_db::manage::create_tag(db.conn(), "VaultChild", None, Some(vault_parent))
                    .unwrap()
                    .id;

            // Public parent container with a public child (must remain visible).
            let pub_parent = phoenix_db::manage::create_tag(db.conn(), "PublicParent", None, None)
                .unwrap()
                .id;
            let pub_child =
                phoenix_db::manage::create_tag(db.conn(), "PublicChild", None, Some(pub_parent))
                    .unwrap()
                    .id;

            // Truly unused tag (0 assignments anywhere — stays visible).
            let _unused = phoenix_db::manage::create_tag(db.conn(), "UnusedTag", None, None)
                .unwrap()
                .id;

            let mut pub_item = seed_item(1, "VPUB00000001", "public");
            pub_item.folders = vec![FolderId(1)];
            pub_item.tags = vec![TagAssignment {
                tag_id: pub_child,
                suggested: false,
                provenance: Provenance {
                    source: "user".into(),
                    updated_at_ms: 1,
                    confidence_bps: None,
                },
            }];
            let mut vault_item = seed_item(2, "VVLT00000002", "vault");
            vault_item.folders = vec![FolderId(2)];
            vault_item.tags = vec![TagAssignment {
                tag_id: vault_child,
                suggested: false,
                provenance: Provenance {
                    source: "user".into(),
                    updated_at_ms: 1,
                    confidence_bps: None,
                },
            }];
            db.upsert_items_batch(&[pub_item, vault_item]).unwrap();
        }

        // Default status hides VaultGrandparent, VaultParent, and VaultChild (leaving 3 visible tags).
        let status_default = run_status_local_with_locked(&db_path, false).unwrap();
        assert_eq!(status_default["tags"], 3);
        let status_all = run_status_local_with_locked(&db_path, true).unwrap();
        assert_eq!(status_all["tags"], 6);

        // Default query rejects vault-only container parent & grandparent as unknown tags.
        assert!(run_query_with_locked(&db_path, "tag:VaultParent", 20, false).is_err());
        assert!(run_query_with_locked(&db_path, "tag:VaultGrandparent", 20, false).is_err());
        assert!(run_query_with_locked(&db_path, "tag:VaultChild", 20, false).is_err());

        // PublicParent container still resolves PublicChild.
        let q_pub = run_query_with_locked(&db_path, "tag:PublicParent", 20, false).unwrap();
        assert_eq!(q_pub["total"], 1);

        // With `--include-locked`, VaultGrandparent and VaultParent resolve the vault item.
        let q_vault_gp = run_query_with_locked(&db_path, "tag:VaultGrandparent", 20, true).unwrap();
        assert_eq!(q_vault_gp["total"], 1);
        assert_eq!(q_vault_gp["items"][0]["id"], 2);
    }

    #[tokio::test]
    async fn storage_backup_create_list_and_restore_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        let dest = dir.path().join("backups");

        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            db.upsert_items_batch(&[seed_item(1, "CLIBK0000001", "before")])
                .unwrap();
        }

        // Create backup via CLI parsing + dispatch.
        let create_cli = Cli::try_parse_from([
            "suzaku-cli",
            "--db",
            db_path.to_str().unwrap(),
            "storage",
            "backup",
            "create",
            "--dest",
            dest.to_str().unwrap(),
            "--reason",
            "manual",
            "--keep",
            "5",
            "--json",
        ])
        .unwrap();
        assert!(create_cli.json);
        let (_, created_json) = dispatch(&create_cli).await.unwrap();
        let backup_path = PathBuf::from(created_json["backup"]["path"].as_str().unwrap());
        assert!(backup_path.is_file());
        assert_eq!(created_json["backup"]["metadata"]["item_count"], 1);

        // List backups via CLI (`--json` after subcommand works because global = true).
        let list_cli = Cli::try_parse_from([
            "suzaku-cli",
            "--db",
            db_path.to_str().unwrap(),
            "storage",
            "backup",
            "list",
            "--dest",
            dest.to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let (_, list_json) = dispatch(&list_cli).await.unwrap();
        assert_eq!(list_json["count"], 1);

        // Mutate live DB by adding a second item.
        {
            let mut db = PhoenixDb::open(&db_path).unwrap();
            db.upsert_items_batch(&[seed_item(2, "CLIBK0000002", "after")])
                .unwrap();
        }

        // Restore first backup via CLI.
        let restore_cli = Cli::try_parse_from([
            "suzaku-cli",
            "--db",
            db_path.to_str().unwrap(),
            "storage",
            "backup",
            "restore",
            backup_path.to_str().unwrap(),
            "--dest",
            dest.to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let (_, restored_json) = dispatch(&restore_cli).await.unwrap();
        assert_eq!(restored_json["restored"]["item_count"], 1);
        let safety_path = PathBuf::from(
            restored_json["restored"]["pre_restore_backup"]["path"]
                .as_str()
                .unwrap(),
        );
        assert!(safety_path.is_file());

        // Live DB now has 1 item ("before"), while Pre-Restore safety backup has 2 items.
        let live_db = PhoenixDb::open(&db_path).unwrap();
        let live_count: i64 = live_db
            .conn()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(live_count, 1);
        let safety_db = PhoenixDb::open(&safety_path).unwrap();
        let safety_count: i64 = safety_db
            .conn()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(safety_count, 2);
    }

    #[test]
    fn resolve_cli_backup_dir_fails_closed_on_corrupt_or_symlinked_settings() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        let user_dir = dir.path().join("user");
        std::fs::create_dir_all(&user_dir).unwrap();
        let layout = phoenix_db::layout::Layout::legacy(&db_path, None);

        // Missing settings file -> falls back cleanly to default backup dir under user_dir.
        let default_dir = resolve_cli_backup_dir(&layout, Some(&user_dir), None).unwrap();
        assert!(default_dir.starts_with(user_dir.join("backups")));

        // Corrupt settings JSON -> must fail closed instead of silently using defaults.
        let settings_path = user_dir.join(phoenix_db::layout::DESKTOP_SETTINGS_FILE);
        std::fs::write(&settings_path, "{ not valid json").unwrap();
        assert!(resolve_cli_backup_dir(&layout, Some(&user_dir), None).is_err());

        // Symlinked settings file -> must fail closed.
        #[cfg(unix)]
        {
            std::fs::remove_file(&settings_path).unwrap();
            let target = dir.path().join("real-settings.json");
            std::fs::write(&target, "{}").unwrap();
            std::os::unix::fs::symlink(&target, &settings_path).unwrap();
            assert!(resolve_cli_backup_dir(&layout, Some(&user_dir), None).is_err());
        }
    }
}
