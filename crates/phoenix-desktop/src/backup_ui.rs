//! Settings → Library → Backup tab, off-thread backup listing/creation, and restore confirmation
//! flow for `phoenix-desktop`.
//!
//! All disk scanning, online SQLite backup creation, verification, and restore run strictly off
//! the UI thread; [`DesktopState::drain_backup_jobs`] drains completed jobs inside `on_poll` and
//! returns `true` whenever state changed.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use phoenix_db::layout::{
    BackupCadence, BackupEntry, BackupOptions, BackupReason, BackupReport,
    MAX_BACKUP_RETENTION_COUNT, MIN_BACKUP_RETENTION_COUNT, create_backup, library_identity,
    list_backups, read_backup_prefs, resolve_backup_dir, run_scheduled_backup_if_due,
};
use rune::{El, Tx, col, icon, row, text};

use crate::assets;
use crate::dialogs::Dialog;
use crate::library::LiveLibrary;
use crate::settings::{
    card, format_thousands, segmented_control, setting_row, setting_row_stacked, small_button,
    toggle_switch,
};
use crate::settings_sections::{card_title, divider, tab_body};
use crate::state::{DesktopState, JobSlot};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_META, TYPE_META_MEDIUM, TYPE_MICRO, TYPE_MICRO_CONTROL,
    TYPE_MICRO_SEMIBOLD, TYPE_MICRO_TABULAR, rgba,
};

type BackupListResult = Result<(PathBuf, Vec<BackupEntry>), String>;

/// Non-persisted backup UI state on [`DesktopState`].
#[derive(Clone, Default)]
pub struct BackupRuntime {
    /// Cached backups for the active library at `scanned_dir`, newest first.
    pub entries: Vec<BackupEntry>,
    /// Destination directory scanned for `entries`.
    pub scanned_dir: Option<PathBuf>,
    /// Last scan or backup error message shown inline in Settings → Backup.
    pub error: Option<String>,
    /// Off-thread directory scan job.
    pub list_job: Option<JobSlot<BackupListResult>>,
    /// Off-thread manual backup job.
    pub create_job: Option<JobSlot<Result<BackupReport, String>>>,
    /// Snapshot selected for confirmation in [`Dialog::RestoreBackup`].
    pub pending_restore: Option<BackupEntry>,
}

impl BackupRuntime {
    pub fn has_pending_job(&self) -> bool {
        self.list_job.is_some() || self.create_job.is_some()
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

/// Runs one standalone desktop scheduled-backup fallback tick.
///
/// Shares the exact `desktop_settings.json` backup policy and `.suzaku-backup.lock` + cadence
/// check with `phoenixd`, so if `phoenixd` already wrote a `Scheduled` snapshot within the
/// cadence window (or is writing one now), this returns `Ok(None)` without duplicating.
pub fn run_desktop_backup_fallback_tick(
    db_path: &Path,
    settings_path: &Path,
    base_user_dir: &Path,
    now_ms: i64,
) -> Result<Option<BackupReport>, phoenix_db::layout::LayoutError> {
    let prefs = read_backup_prefs(settings_path)?;
    if !prefs.backup_enabled {
        return Ok(None);
    }
    let library_root = phoenix_db::layout::read_library_root(db_path);
    let dest_dir = resolve_backup_dir(
        &prefs,
        Some(base_user_dir),
        db_path,
        library_root.as_deref(),
    )?;
    run_scheduled_backup_if_due(
        db_path,
        &dest_dir,
        prefs.cadence,
        prefs.effective_retention_count(),
        now_ms,
    )
}

/// Resolves the backup directory for a desktop library given an optional per-user app-data
/// directory. Never falls back to a path inside `layout.library_root` (such as a portable
/// `db_in_library` directory), which [`phoenix_db::layout::validate_backup_destination`] rejects.
fn resolve_desktop_backup_dir(
    prefs: &phoenix_db::layout::BackupPrefs,
    user_dir: Option<&Path>,
    layout: &phoenix_db::layout::Layout,
) -> Option<PathBuf> {
    let base_dir = user_dir.map(Path::to_path_buf).or_else(|| {
        if layout.db_in_library {
            return None;
        }
        let parent = layout
            .db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())?;
        if let Some(root) = layout.library_root.as_deref()
            && (parent == root || parent.starts_with(root))
        {
            return None;
        }
        Some(parent.to_path_buf())
    });
    resolve_backup_dir(
        prefs,
        base_dir.as_deref(),
        &layout.db_path,
        layout.library_root.as_deref(),
    )
    .ok()
}

impl DesktopState {
    /// Pure path computation for the active library's effective backup folder (no disk I/O).
    pub fn resolved_backup_dir(&self) -> Option<PathBuf> {
        let lib = self.live_library.as_ref()?;
        let user_dir = LiveLibrary::user_dir();
        resolve_desktop_backup_dir(&self.prefs.backup, user_dir.as_deref(), &lib.layout)
    }

    /// Scans the active library's backup directory off the UI thread.
    pub fn refresh_backups(&mut self) {
        let Some(lib) = self.live_library.as_ref() else {
            self.backup.entries.clear();
            self.backup.scanned_dir = None;
            self.backup.error = None;
            return;
        };
        let Some(dest_dir) = self.resolved_backup_dir() else {
            self.backup.entries.clear();
            self.backup.scanned_dir = None;
            self.backup.error = Some("Choose a backup folder to view saved backups.".into());
            return;
        };
        let (library_id, _) = library_identity(&lib.db_path, lib.library_root.as_deref());
        let slot: JobSlot<BackupListResult> = Arc::new(Mutex::new(None));
        self.backup.list_job = Some(slot.clone());
        self.backup.error = None;
        let waker = self.waker.clone();
        let spawned = std::thread::Builder::new()
            .name("suzaku-list-backups".into())
            .spawn(move || {
                let res = std::panic::catch_unwind(|| {
                    list_backups(&dest_dir, Some(&library_id))
                        .map(|entries| (dest_dir.clone(), entries))
                })
                .map_err(|_| "Backup scan worker stopped unexpectedly.".to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(res);
                }
                if let Some(wake) = waker {
                    wake();
                }
            });
        if let Err(e) = spawned {
            self.backup.list_job = None;
            self.backup.error = Some(format!("Could not start backup scan ({e})"));
        }
    }

    /// Runs a manual verified backup off the UI thread.
    ///
    /// Safe in Read-Only Mode because backups read the database and stage exclusively inside the
    /// validated backup destination (never writing to the library directory).
    pub fn run_backup_now(&mut self) {
        if self.backup.create_job.is_some() {
            return;
        }
        let Some(lib) = self.live_library.as_ref() else {
            self.status_toast_filter = None;
            self.status_toast = Some("Open a library before creating a backup.".into());
            return;
        };
        let Some(dest_dir) = self.resolved_backup_dir() else {
            self.backup.error = Some("Choose a valid backup destination folder first.".into());
            self.status_toast_filter = None;
            self.status_toast = Some("Choose a backup destination folder first.".into());
            return;
        };
        let db_path = lib.db_path.clone();
        let retention = self.prefs.backup.effective_retention_count();
        let slot: JobSlot<Result<BackupReport, String>> = Arc::new(Mutex::new(None));
        self.backup.create_job = Some(slot.clone());
        self.backup.error = None;
        self.status_toast_filter = None;
        self.status_toast = Some("Backing up library…".into());
        let waker = self.waker.clone();
        let spawned = std::thread::Builder::new()
            .name("suzaku-create-backup".into())
            .spawn(move || {
                let res = std::panic::catch_unwind(|| {
                    create_backup(
                        &db_path,
                        &dest_dir,
                        BackupOptions {
                            reason: BackupReason::Manual,
                            retention_count: Some(retention),
                            now_ms: None,
                        },
                    )
                })
                .map_err(|_| "Backup worker stopped unexpectedly.".to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(res);
                }
                if let Some(wake) = waker {
                    wake();
                }
            });
        if let Err(e) = spawned {
            self.backup.create_job = None;
            self.backup.error = Some(format!("Could not start backup ({e})"));
            self.status_toast = Some(format!("Could not start backup ({e})"));
        }
    }

    /// Opens the explicit restore confirmation dialog for `entry` (blocked in Read-Only Mode).
    pub fn open_restore_backup_dialog(&mut self, entry: BackupEntry) {
        if self.reject_if_read_only("restore a backup") {
            return;
        }
        if self.backup.create_job.is_some() || self.library_is_opening() {
            return;
        }
        self.backup.pending_restore = Some(entry);
        self.open_dialog(Dialog::RestoreBackup);
    }

    /// Confirms the restore dialog: closes overlays and launches the verified off-thread restore
    /// and library reload.
    pub fn confirm_restore_backup(&mut self) {
        if self.reject_if_read_only("restore a backup") {
            self.backup.pending_restore = None;
            self.dialog = None;
            return;
        }
        let Some(entry) = self.backup.pending_restore.take() else {
            self.dialog = None;
            return;
        };
        self.dialog = None;
        self.settings_open = false;
        self.begin_backup_restore(entry);
    }

    /// Drains finished off-thread backup scan and creation jobs. Returns `true` when state changed.
    pub fn drain_backup_jobs(&mut self) -> bool {
        let mut changed = false;

        if let Some(result) = self
            .backup
            .list_job
            .as_ref()
            .and_then(|slot| slot.lock().ok()?.take())
        {
            self.backup.list_job = None;
            changed = true;
            match result {
                Ok((dir, entries)) => {
                    self.backup.scanned_dir = Some(dir);
                    self.backup.entries = entries;
                    self.backup.error = None;
                }
                Err(err) => {
                    self.backup.entries.clear();
                    self.backup.error = Some(err);
                }
            }
        }

        if let Some(result) = self
            .backup
            .create_job
            .as_ref()
            .and_then(|slot| slot.lock().ok()?.take())
        {
            self.backup.create_job = None;
            changed = true;
            self.status_toast_filter = None;
            match result {
                Ok(report) => {
                    self.backup.error = None;
                    self.status_toast = Some(format!(
                        "Backup saved ({} items, {})",
                        format_thousands(report.entry.metadata.item_count as usize),
                        format_bytes(report.entry.metadata.size_bytes),
                    ));
                    self.refresh_backups();
                }
                Err(err) => {
                    self.backup.error = Some(err.clone());
                    self.status_toast = Some(format!("Backup failed: {err}"));
                }
            }
        }

        changed
    }
}

/// Explanation shown inside [`Dialog::RestoreBackup`].
pub fn restore_backup_dialog_message(state: &DesktopState) -> String {
    let Some(entry) = state.backup.pending_restore.as_ref() else {
        return "Restore the selected backup? A Pre-Restore safety backup of your current library will be saved first.".into();
    };
    let when = phoenix_core::time::format_utc_display(entry.metadata.created_at_ms);
    let items = format_thousands(entry.metadata.item_count as usize);
    let size = format_bytes(entry.metadata.size_bytes);
    format!(
        "Restore the {} backup from {when} ({items} items, {size})?\n\n\
         Suzaku will first save a verified Pre-Restore safety backup of your current database, \
         close the library to replace it safely, and reload automatically. \
         If another Suzaku window or background server is open, close it first — otherwise the restore will abort without modifying your current database.",
        entry.metadata.reason.label(),
    )
}

fn reason_badge(reason: BackupReason, theme: &PhoenixTheme) -> El {
    let (bg, border, fg) = match reason {
        BackupReason::Scheduled => (
            theme.accent.alpha(0.14),
            theme.accent.alpha(0.34),
            theme.accent,
        ),
        BackupReason::Manual => (theme.ctl_strong, theme.border_strong, theme.text_primary),
        BackupReason::PreAi => {
            if theme.dark {
                (
                    rgba(168, 85, 247, 0.16),
                    rgba(192, 132, 252, 0.36),
                    rgba(216, 180, 254, 1.0),
                )
            } else {
                (
                    rgba(147, 51, 234, 0.10),
                    rgba(147, 51, 234, 0.28),
                    rgba(126, 34, 206, 1.0),
                )
            }
        }
        BackupReason::PreRestore => {
            if theme.dark {
                (
                    rgba(245, 158, 11, 0.16),
                    rgba(251, 191, 36, 0.38),
                    rgba(253, 224, 71, 1.0),
                )
            } else {
                (
                    rgba(217, 119, 6, 0.12),
                    rgba(217, 119, 6, 0.34),
                    rgba(180, 83, 9, 1.0),
                )
            }
        }
    };
    row()
        .h(20.0)
        .px(7.0)
        .center()
        .radius(ui::RADIUS_CONTROL)
        .fill(bg)
        .border(1.0, border)
        .child(text(reason.label()).font(TYPE_MICRO_SEMIBOLD).color(fg))
}

fn retention_controls(current: usize, theme: &PhoenixTheme) -> El {
    let presets: [usize; 4] = [5, 10, 14, 30];
    let mut strip = row().gap(6.0).center_y().shrink();
    for count in presets {
        let active = current == count;
        strip = strip.child(
            row()
                .key(format!("set-backup-retention-{count}"))
                .h(26.0)
                .px(9.0)
                .center()
                .radius(ui::RADIUS_CONTROL)
                .fill(if active { theme.accent_fill } else { theme.ctl })
                .border(
                    1.0,
                    if active {
                        theme.accent_fill
                    } else {
                        theme.border
                    },
                )
                .role("button")
                .label(format!("Keep {count} backups"))
                .focusable(true)
                .hover_brightness(1.06)
                .on_press(move |s: &mut DesktopState| {
                    s.prefs.backup.retention_count = count;
                    s.save_prefs();
                })
                .child(
                    text(count.to_string())
                        .font(TYPE_MICRO_TABULAR)
                        .color(if active {
                            theme.on_accent
                        } else {
                            theme.text_primary
                        }),
                ),
        );
    }

    let dec_enabled = current > MIN_BACKUP_RETENTION_COUNT;
    let inc_enabled = current < MAX_BACKUP_RETENTION_COUNT;

    let mut dec = row()
        .key("set-backup-retention-dec")
        .size(26.0, 26.0)
        .center()
        .radius(ui::RADIUS_CONTROL)
        .fill(theme.ctl)
        .border(1.0, theme.border)
        .role("button")
        .label("Decrease backup retention count")
        .child(text("−").font(TYPE_META_MEDIUM).color(if dec_enabled {
            theme.text_primary
        } else {
            theme.text_tertiary
        }));
    if dec_enabled {
        dec = dec
            .focusable(true)
            .hover_fill(theme.ctl_strong)
            .on_press(|s: &mut DesktopState| {
                let next = s
                    .prefs
                    .backup
                    .effective_retention_count()
                    .saturating_sub(1)
                    .max(MIN_BACKUP_RETENTION_COUNT);
                s.prefs.backup.retention_count = next;
                s.save_prefs();
            });
    }

    let mut inc = row()
        .key("set-backup-retention-inc")
        .size(26.0, 26.0)
        .center()
        .radius(ui::RADIUS_CONTROL)
        .fill(theme.ctl)
        .border(1.0, theme.border)
        .role("button")
        .label("Increase backup retention count")
        .child(text("+").font(TYPE_META_MEDIUM).color(if inc_enabled {
            theme.text_primary
        } else {
            theme.text_tertiary
        }));
    if inc_enabled {
        inc = inc
            .focusable(true)
            .hover_fill(theme.ctl_strong)
            .on_press(|s: &mut DesktopState| {
                let next = s
                    .prefs
                    .backup
                    .effective_retention_count()
                    .saturating_add(1)
                    .min(MAX_BACKUP_RETENTION_COUNT);
                s.prefs.backup.retention_count = next;
                s.save_prefs();
            });
    }

    strip
        .child(dec)
        .child(
            text(format!("{current} snapshots"))
                .key("set-backup-retention-value")
                .font(TYPE_MICRO_TABULAR)
                .color(theme.text_secondary),
        )
        .child(inc)
}

/// Renders Settings → Library → Backup.
pub fn backup_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let prefs = &state.prefs.backup;
    let has_library = state.live_library.is_some();
    let busy = state.backup.create_job.is_some();
    let scanning = state.backup.list_job.is_some();
    let read_only = state.is_read_only();
    let using_default = prefs.custom_destination().is_none();

    let dest_display = state
        .resolved_backup_dir()
        .map(|p| p.display().to_string())
        .or_else(|| prefs.custom_destination().map(|p| p.display().to_string()))
        .unwrap_or_else(|| "Default app data backups folder".to_string());

    let choose_btn = small_button(
        "set-backup-choose-folder",
        "Choose Folder…",
        &assets::FOLDER_OPEN,
        theme,
    )
    .on_press_tx(|_s: &mut DesktopState, tx: &mut Tx| {
        tx.open_folder(
            rune::FileDialogOptions {
                title: "Choose Library Backup Folder".to_string(),
                ..rune::FileDialogOptions::default()
            },
            |s: &mut DesktopState, result, _tx| {
                if let Ok(Some(dir)) = result {
                    s.prefs.backup.destination = dir.display().to_string();
                    s.save_prefs();
                    s.refresh_backups();
                }
            },
        );
    });

    let mut reset_btn = row()
        .key("set-backup-reset-folder")
        .h(28.0)
        .px(10.0)
        .center()
        .radius(ui::RADIUS_CONTROL)
        .fill(theme.ctl)
        .border(1.0, theme.border)
        .role("button")
        .label("Reset backup folder to default")
        .child(
            text("Reset to Default")
                .font(TYPE_MICRO_CONTROL)
                .color(if using_default {
                    theme.text_tertiary
                } else {
                    theme.text_primary
                }),
        );
    if !using_default {
        reset_btn = reset_btn
            .focusable(true)
            .hover_fill(theme.ctl_strong)
            .on_press(|s: &mut DesktopState| {
                s.prefs.backup.destination.clear();
                s.save_prefs();
                s.refresh_backups();
            });
    }

    let destination_card = card(theme)
        .key("settings-backup-destination")
        .child(card_title("Backup Destination", theme))
        .child(
            text("Versioned SQLite snapshots are stored separately from portable handoff snapshots so your active catalog and WAL journal are never stalled.")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        )
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .px(10.0)
                .py(8.0)
                .radius(ui::RADIUS_CONTROL)
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .child(
                    text(dest_display)
                        .key("set-backup-dest-path")
                        .font(TYPE_META)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .children(using_default.then(|| {
                    row()
                        .h(20.0)
                        .px(6.0)
                        .center()
                        .radius(ui::RADIUS_CONTROL)
                        .fill(theme.accent.alpha(0.14))
                        .child(
                            text("Default")
                                .font(TYPE_MICRO_SEMIBOLD)
                                .color(theme.accent),
                        )
                })),
        )
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .child(choose_btn)
                .child(reset_btn),
        );

    let backup_now_label = if busy { "Backing up…" } else { "Back Up Now" };
    let mut backup_now_btn =
        row()
            .key("set-backup-now")
            .h(30.0)
            .px(14.0)
            .gap(6.0)
            .center()
            .radius(ui::RADIUS_CONTROL)
            .fill(if has_library && !busy {
                theme.accent_fill
            } else {
                theme.ctl
            })
            .border(
                1.0,
                if has_library && !busy {
                    theme.accent_fill
                } else {
                    theme.border
                },
            )
            .role("button")
            .label(backup_now_label)
            .child(text(backup_now_label).font(TYPE_MICRO_SEMIBOLD).color(
                if has_library && !busy {
                    theme.on_accent
                } else {
                    theme.text_tertiary
                },
            ));
    if has_library && !busy {
        backup_now_btn = backup_now_btn
            .focusable(true)
            .hover_brightness(1.06)
            .press_scale(0.97)
            .on_press(DesktopState::run_backup_now);
    }

    let schedule_card = card(theme)
        .key("settings-backup-schedule")
        .child(card_title("Schedule & Safety", theme))
        .child(setting_row(
            "Enable Scheduled Backups",
            "Automatically save verified versioned snapshots on the chosen cadence while Suzaku or suzakud is running.",
            toggle_switch(
                "set-backup-enabled",
                "Enable Scheduled Backups",
                prefs.backup_enabled,
                theme,
                |s: &mut DesktopState| {
                    s.prefs.backup.backup_enabled = !s.prefs.backup.backup_enabled;
                    s.save_prefs();
                },
            ),
            theme,
        ))
        .child(divider(theme))
        .child(setting_row_stacked(
            "Schedule Cadence",
            "How often scheduled backups run (deduplicated between suzakud and Suzaku Desktop).",
            segmented_control(
                "set-backup-cadence",
                prefs.cadence,
                &[
                    (BackupCadence::Daily.label(), BackupCadence::Daily),
                    (BackupCadence::Weekly.label(), BackupCadence::Weekly),
                ],
                theme,
                |s: &mut DesktopState, cadence| {
                    s.prefs.backup.cadence = cadence;
                    s.save_prefs();
                },
            ),
            theme,
        ))
        .child(divider(theme))
        .child(setting_row_stacked(
            "Retention Count",
            "Snapshots beyond this count are pruned only after a new backup verifies cleanly. Pre-Restore safety copies are preserved.",
            retention_controls(prefs.effective_retention_count(), theme),
            theme,
        ))
        .child(divider(theme))
        .child(setting_row(
            "Automatic Pre-AI Backup",
            "Save one daily verified checkpoint before the first MCP or AI assistant write to the library.",
            toggle_switch(
                "set-backup-pre-ai",
                "Automatic Pre-AI Backup",
                prefs.pre_ai_backup_enabled,
                theme,
                |s: &mut DesktopState| {
                    s.prefs.backup.pre_ai_backup_enabled = !s.prefs.backup.pre_ai_backup_enabled;
                    s.save_prefs();
                },
            ),
            theme,
        ))
        .child(divider(theme))
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(10.0)
                .center_y()
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .shrink()
                        .gap(2.0)
                        .child(
                            text("Manual Backup")
                                .font(TYPE_BODY_MEDIUM)
                                .color(theme.text_primary)
                                .w_full()
                                .truncate(),
                        )
                        .child(
                            text("Create a verified snapshot immediately using online SQLite backup.")
                                .font(TYPE_MICRO)
                                .color(theme.text_tertiary)
                                .w_full()
                                .wrap(),
                        ),
                )
                .child(backup_now_btn),
        );

    let mut refresh_btn = small_button("set-backup-refresh", "Refresh", &assets::REFRESH, theme);
    if has_library && !scanning {
        refresh_btn = refresh_btn.on_press(DesktopState::refresh_backups);
    }

    let mut snapshots_card = card(theme).key("settings-backup-snapshots").child(
        row()
            .w_full()
            .min_w(0.0)
            .gap(8.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .shrink()
                    .gap(2.0)
                    .child(card_title("Saved Backups", theme))
                    .child(
                        text(if scanning {
                            "Scanning backup folder…".to_string()
                        } else {
                            format!(
                                "{} saved {}",
                                state.backup.entries.len(),
                                if state.backup.entries.len() == 1 {
                                    "snapshot"
                                } else {
                                    "snapshots"
                                }
                            )
                        })
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary),
                    ),
            )
            .child(refresh_btn),
    );

    if read_only {
        snapshots_card = snapshots_card.child(
            row()
                .key("set-backup-readonly-notice")
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(7.0)
                .radius(ui::RADIUS_CONTROL)
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .child(
                    text("Read-Only Mode is active: you can still create backups, but restoring a backup is disabled until Read-Only Mode is turned off.")
                        .font(TYPE_MICRO)
                        .color(theme.text_secondary)
                        .w_full()
                        .wrap(),
                ),
        );
    }

    if let Some(err) = state.backup.error.as_ref() {
        snapshots_card = snapshots_card.child(
            row()
                .key("set-backup-error")
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(8.0)
                .radius(ui::RADIUS_CONTROL)
                .fill(theme.destructive.alpha(0.12))
                .border(1.0, theme.destructive.alpha(0.35))
                .child(
                    text(err.clone())
                        .font(TYPE_MICRO)
                        .color(theme.destructive)
                        .w_full()
                        .wrap(),
                ),
        );
    }

    if state.backup.entries.is_empty() {
        snapshots_card = snapshots_card.child(
            text(if !has_library {
                "Open a library to manage versioned backups."
            } else if scanning {
                "Looking for saved backups…"
            } else {
                "No backups saved yet. Click “Back Up Now” or enable scheduled backups above."
            })
            .key("set-backup-empty")
            .font(TYPE_META)
            .color(theme.text_tertiary)
            .w_full()
            .wrap(),
        );
    } else {
        for (idx, entry) in state.backup.entries.iter().enumerate() {
            if idx > 0 {
                snapshots_card = snapshots_card.child(divider(theme));
            }
            let when = phoenix_core::time::format_utc_display(entry.metadata.created_at_ms);
            let detail = format!(
                "{} items · {}",
                format_thousands(entry.metadata.item_count as usize),
                format_bytes(entry.metadata.size_bytes),
            );
            let restore_enabled = has_library && !read_only && !busy;
            let entry_for_click = entry.clone();
            let mut restore_btn = row()
                .key(format!("set-backup-restore-{idx}"))
                .h(26.0)
                .px(10.0)
                .gap(5.0)
                .center()
                .radius(ui::RADIUS_CONTROL)
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .role("button")
                .label(format!("Restore backup from {when}"))
                .child(icon(&assets::REFRESH, 12.0).color(if restore_enabled {
                    theme.text_primary
                } else {
                    theme.text_tertiary
                }))
                .child(
                    text("Restore")
                        .font(TYPE_MICRO_CONTROL)
                        .color(if restore_enabled {
                            theme.text_primary
                        } else {
                            theme.text_tertiary
                        }),
                );
            if restore_enabled {
                restore_btn = restore_btn
                    .focusable(true)
                    .hover_fill(theme.ctl_strong)
                    .press_scale(0.97)
                    .on_press(move |s: &mut DesktopState| {
                        s.open_restore_backup_dialog(entry_for_click.clone());
                    });
            }

            snapshots_card = snapshots_card.child(
                row()
                    .key(format!("set-backup-row-{idx}"))
                    .w_full()
                    .min_w(0.0)
                    .gap(10.0)
                    .center_y()
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .shrink()
                            .gap(3.0)
                            .child(
                                row()
                                    .w_full()
                                    .min_w(0.0)
                                    .gap(8.0)
                                    .center_y()
                                    .child(
                                        text(when)
                                            .font(TYPE_BODY_MEDIUM)
                                            .color(theme.text_primary)
                                            .shrink()
                                            .truncate(),
                                    )
                                    .child(reason_badge(entry.metadata.reason, theme)),
                            )
                            .child(
                                text(detail)
                                    .font(TYPE_MICRO_TABULAR)
                                    .color(theme.text_tertiary)
                                    .w_full()
                                    .truncate(),
                            ),
                    )
                    .child(restore_btn),
            );
        }
    }

    tab_body()
        .child(destination_card)
        .child(schedule_card)
        .child(snapshots_card)
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_db::PhoenixDb;
    use phoenix_db::layout::{BackupCadence, BackupOptions, BackupPrefs, BackupReason};

    fn seed_db(path: &Path, items: &[(i64, &str)]) {
        let db = PhoenixDb::open(path).unwrap();
        for (id, name) in items {
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                     VALUES (?1, ?2, ?3, 'png', 'image', 1000, 1000, '')",
                    rusqlite::params![id, format!("DSKBK{id:07}"), name],
                )
                .unwrap();
        }
    }

    #[test]
    fn standalone_fallback_timer_runs_when_due_and_dedupes_with_daemon_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        let dest = dir.path().join("backups");
        let settings_path = dir.path().join("desktop_settings.json");
        seed_db(&db_path, &[(1, "one")]);

        let prefs = BackupPrefs {
            destination: dest.display().to_string(),
            backup_enabled: true,
            cadence: BackupCadence::Daily,
            retention_count: 14,
            pre_ai_backup_enabled: true,
        };
        std::fs::write(
            &settings_path,
            serde_json::json!({ "backup": prefs }).to_string(),
        )
        .unwrap();

        let t0 = 1_767_052_800_000i64;
        // Simulate phoenixd already having created a Scheduled backup 2 hours ago.
        let daemon_backup = create_backup(
            &db_path,
            &dest,
            BackupOptions {
                reason: BackupReason::Scheduled,
                retention_count: Some(14),
                now_ms: Some(t0 - 2 * 3600 * 1000),
            },
        )
        .unwrap();
        assert!(daemon_backup.entry.path.is_file());

        // Desktop fallback tick within cadence window MUST skip (dedupe).
        let skipped =
            run_desktop_backup_fallback_tick(&db_path, &settings_path, dir.path(), t0).unwrap();
        assert!(skipped.is_none());
        assert_eq!(list_backups(&dest, None).unwrap().len(), 1);

        // Once 24h have elapsed since the daemon's snapshot, standalone fallback writes a new one.
        let due = run_desktop_backup_fallback_tick(
            &db_path,
            &settings_path,
            dir.path(),
            t0 + 23 * 3600 * 1000,
        )
        .unwrap();
        assert!(due.is_some());
        assert_eq!(list_backups(&dest, None).unwrap().len(), 2);
    }

    #[test]
    fn desktop_async_backup_list_and_read_only_restore_guard() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        let dest = dir.path().join("backups");
        seed_db(&db_path, &[(1, "alpha"), (2, "beta")]);

        let lib = Arc::new(LiveLibrary::open(&db_path).unwrap());
        let boot = lib.bootstrap().unwrap();
        let mut state = DesktopState::from_library(lib, boot);
        state.prefs.backup.destination = dest.display().to_string();

        // Trigger async backup creation off the UI thread.
        state.run_backup_now();
        assert!(state.backup.create_job.is_some());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut saw_drain = false;
        while state.backup.create_job.is_some() || state.backup.list_job.is_some() {
            assert!(std::time::Instant::now() < deadline, "backup job timed out");
            if state.drain_backup_jobs() {
                saw_drain = true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(saw_drain, "drain_backup_jobs must report completion");
        assert_eq!(state.backup.entries.len(), 1);
        assert_eq!(state.backup.entries[0].metadata.item_count, 2);

        // Read-Only Mode must block opening or confirming a restore, while allowing manual backup.
        state.prefs.read_only_mode = true;
        let entry = state.backup.entries[0].clone();
        state.open_restore_backup_dialog(entry.clone());
        assert_ne!(state.dialog, Some(Dialog::RestoreBackup));
        assert!(state.backup.pending_restore.is_none());

        // Turn Read-Only Mode off -> dialog opens and confirmation restores & reloads cleanly!
        state.prefs.read_only_mode = false;
        // Add a third item to live DB before restoring back to the 2-item backup.
        seed_db(&db_path, &[(3, "gamma")]);

        state.open_restore_backup_dialog(entry);
        assert_eq!(state.dialog, Some(Dialog::RestoreBackup));
        state.confirm_restore_backup();
        assert!(state.library_preparing.is_some());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while state.library_preparing.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "restore reload timed out"
            );
            if let Some(err) = state
                .library_preparing
                .as_ref()
                .and_then(|p| p.error.as_ref())
            {
                panic!("backup restore failed: {err}");
            }
            state.drain_library_open();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // Restored library has 2 items again, and a PreRestore safety backup with 3 items exists!
        let restored_count: i64 = PhoenixDb::open_reader(&db_path)
            .unwrap()
            .conn()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(restored_count, 2);
        let all = list_backups(&dest, None).unwrap();
        assert!(
            all.iter().any(
                |e| e.metadata.reason == BackupReason::PreRestore && e.metadata.item_count == 3
            ),
            "expected PreRestore safety backup with 3 items, found: {all:?}"
        );
    }

    #[test]
    fn settings_backup_tab_and_library_menu_entries_present_and_respect_read_only() {
        use crate::app_menu::{MenuAction, MenuEntry, MenuSection, section_entries};
        use crate::settings::{SETTINGS_GROUPS, settings_tab_matches};
        use crate::state::SettingsTab;

        // Backup tab is registered under the Library group in Settings and matches search terms.
        let library_tabs = SETTINGS_GROUPS
            .iter()
            .find(|(heading, _)| *heading == "Library")
            .map(|(_, tabs)| *tabs)
            .expect("Library group exists");
        assert!(library_tabs.contains(&SettingsTab::Backup));
        assert!(settings_tab_matches(SettingsTab::Backup, "backup"));
        assert!(settings_tab_matches(SettingsTab::Backup, "restore"));
        assert!(settings_tab_matches(SettingsTab::Backup, "pre-ai"));

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        seed_db(&db_path, &[(1, "item")]);
        let lib = Arc::new(LiveLibrary::open(&db_path).unwrap());
        let boot = lib.bootstrap().unwrap();
        let mut state = DesktopState::from_library(lib, boot);

        let entries = section_entries(&state, MenuSection::Library);
        let find_action = |entries: &[MenuEntry], target: MenuAction| {
            entries.iter().find_map(|e| match e {
                MenuEntry::Item {
                    label,
                    enabled,
                    action,
                    ..
                } if *action == target => Some((label.clone(), *enabled)),
                _ => None,
            })
        };
        let (backup_label, backup_enabled) = find_action(&entries, MenuAction::BackupLibraryNow)
            .expect("Back Up Library Now menu item");
        assert_eq!(backup_label, "Back Up Library Now");
        assert!(backup_enabled);
        let (restore_label, restore_enabled) = find_action(&entries, MenuAction::RestoreFromBackup)
            .expect("Restore from Backup menu item");
        assert!(restore_label.starts_with("Restore from Backup"));
        assert!(restore_enabled);

        // In Read-Only Mode, Restore from Backup is disabled while Back Up Library Now stays enabled.
        state.prefs.read_only_mode = true;
        let ro_entries = section_entries(&state, MenuSection::Library);
        assert_eq!(
            find_action(&ro_entries, MenuAction::BackupLibraryNow).map(|(_, en)| en),
            Some(true)
        );
        assert_eq!(
            find_action(&ro_entries, MenuAction::RestoreFromBackup).map(|(_, en)| en),
            Some(false)
        );
    }

    #[test]
    fn read_only_backup_writes_zero_files_to_adopted_library_directory() {
        let dir = tempfile::tempdir().unwrap();
        let lib_root = dir.path().join("Gallery.library");
        std::fs::create_dir_all(lib_root.join("images")).unwrap();
        std::fs::write(lib_root.join("metadata.json"), b"{}").unwrap();
        let db_dir = dir.path().join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("suzaku.db");
        seed_db(&db_path, &[(1, "art")]);
        {
            let db = PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [lib_root.to_string_lossy().as_ref()],
                )
                .unwrap();
        }
        let dest = dir.path().join("backups");

        // Snapshot library directory entries before backup.
        let before: Vec<_> = std::fs::read_dir(&lib_root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();

        let lib = Arc::new(LiveLibrary::open(&db_path).unwrap());
        let boot = lib.bootstrap().unwrap();
        let mut state = DesktopState::from_library(lib, boot);
        state.prefs.read_only_mode = true;
        state.prefs.backup.destination = dest.display().to_string();

        state.run_backup_now();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while state.backup.create_job.is_some() || state.backup.list_job.is_some() {
            assert!(std::time::Instant::now() < deadline);
            state.drain_backup_jobs();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(state.backup.entries.len(), 1);

        let after: Vec<_> = std::fs::read_dir(&lib_root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            before, after,
            "backup in Read-Only Mode must write zero files into the library directory"
        );
    }

    #[test]
    fn resolved_backup_dir_never_falls_back_inside_portable_library_root() {
        let dir = tempfile::tempdir().unwrap();
        let lib_root = dir.path().join("Portable.library");
        std::fs::create_dir_all(lib_root.join("images")).unwrap();
        std::fs::write(lib_root.join("metadata.json"), b"{}").unwrap();
        let seed_path = dir.path().join("seed.db");
        seed_db(&seed_path, &[(1, "one")]);
        {
            let db = PhoenixDb::open(&seed_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [lib_root.to_string_lossy().as_ref()],
                )
                .unwrap();
        }
        let user_dir = dir.path().join("user");
        std::fs::create_dir_all(&user_dir).unwrap();
        let (layout, _) =
            phoenix_db::layout::prepare_with(&seed_path, Some(&user_dir), Some(true), &mut |_| {})
                .unwrap();
        assert!(layout.portable && layout.db_in_library);

        let lib = Arc::new(LiveLibrary::open(&layout.db_path).unwrap());
        let boot = lib.bootstrap().unwrap();
        let mut state = DesktopState::from_library(lib, boot);
        // When no user_dir is available and no custom destination is set, a portable db_in_library
        // layout must resolve to None instead of falling back inside Portable.library.
        assert!(
            resolve_desktop_backup_dir(&state.prefs.backup, None, &layout).is_none(),
            "portable db_in_library must not fall back inside library_root"
        );
        // With a user_dir, it resolves cleanly under user_dir/backups/<slug> (outside library_root).
        let with_user =
            resolve_desktop_backup_dir(&state.prefs.backup, Some(&user_dir), &layout).unwrap();
        assert!(with_user.starts_with(user_dir.join("backups")));
        assert!(!with_user.starts_with(&lib_root));

        // Setting an explicit destination works even without user_dir.
        let custom = dir.path().join("custom-backups");
        state.prefs.backup.destination = custom.display().to_string();
        assert_eq!(
            resolve_desktop_backup_dir(&state.prefs.backup, None, &layout),
            Some(custom.clone())
        );
        assert_eq!(state.resolved_backup_dir(), Some(custom));
    }
}
