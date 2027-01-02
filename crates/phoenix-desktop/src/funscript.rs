//! Funscript plugin (installed from `Fredddi43/suzaku-plugins` and toggled in Settings → Plugins):
//! plays a script alongside the built-in video player and drives devices from it.
//!
//! * [`matching`]: finds the script for a video (chosen by the user, next to the file, or a funscript
//!   item in the same library folder) and parses it, off the UI thread.
//! * the session in this file: which video is active, its script, per-video offset / invert (stored in
//!   the `funscript_links` table, never in the library), and the poll hook that feeds the player's
//!   position to the device engine.
//! * [`engine`], [`scheduler`], [`handy`], [`buttplug`], [`ws`]: the Handy (cloud API script sync)
//!   and Intiface (Buttplug over a local websocket) backends. Devices stop on pause, seek away,
//!   viewer close, plugin off, connection loss, app exit and when the UI stops reporting.
//! * [`settings`]: the Handy Application ID / connection key and the Intiface address, kept in their
//!   own file, not in the preferences.
//! * [`ui`]: the seek-bar heatmap, the live position graph, the Funscript panel and the settings card.
//!
//! Only the script file leaves the machine, and only to the Handy's script host when the user
//! connects a Handy. Nothing here runs for a video without a script beyond one background lookup
//! when the viewer opens it.

pub mod automatch;
pub mod buttplug;
pub mod engine;
pub mod handy;
pub mod matching;
pub mod pool;
pub mod scheduler;
pub mod settings;
pub mod ui;
pub mod watch;
pub mod ws;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use phoenix_core::{FolderId, ItemId};
use phoenix_db::funscript::{
    FunscriptLink, LibraryScript, LinkTarget, MAX_OFFSET_MS, PoolSummary,
    funscripts_in_video_folders_excluding_folders, search_library_funscripts_excluding_folders,
    search_pool_funscripts_excluding_folders,
};
use phoenix_media::funscript::{Funscript, Source};

use crate::library::LiveLibrary;
use crate::state::DesktopState;

use engine::Loaded;
use scheduler::Sample;

/// The Funscript plugin's id (Settings → Plugins).
pub const PLUGIN_ID: &str = "funscript";
/// Quiet time after an offset / invert change before it is saved.
const SAVE_DELAY_S: f64 = 0.6;
/// Heatmap resolution (slices of the clip).
const HEAT_BINS: usize = 300;
/// Library scripts offered by the picker.
const PICKER_LIMIT: usize = 40;

/// Whether the Funscript plugin is installed and enabled in Settings → Plugins.
pub fn enabled(state: &DesktopState) -> bool {
    crate::plugins::is_plugin_enabled(state, PLUGIN_ID)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Load {
    Idle,
    Resolving,
    NoScript,
    Error(String),
    Ready,
}

/// The script playing with the current video.
pub struct Active {
    pub name: String,
    pub origin: String,
    pub source: Source,
    pub script: Arc<Funscript>,
    /// `(axis, actions)` of the sibling axes shown in the panel.
    pub axes: Vec<(String, usize)>,
    pub offset_ms: i32,
    /// The user's invert toggle (the file's own flag is applied on top).
    pub user_invert: bool,
    heat: RefCell<(u64, Vec<f32>)>,
}

impl Active {
    pub fn effective_invert(&self) -> bool {
        self.script.effective_inverted(self.user_invert)
    }

    /// Speed slices over `duration_ms` (cached per duration).
    pub fn heat(&self, duration_ms: u64) -> Vec<f32> {
        let duration = duration_ms.max(self.script.duration_ms());
        let mut cache = self.heat.borrow_mut();
        if cache.0 != duration || cache.1.is_empty() {
            *cache = (duration, self.script.speed_buckets(duration, HEAT_BINS));
        }
        cache.1.clone()
    }

    fn loaded(&self) -> Loaded {
        Loaded {
            script: self.script.clone(),
            invert: self.effective_invert(),
            offset_ms: i64::from(self.offset_ms),
        }
    }
}

/// One entry shown in the Viewer Funscript panel's "From script pool" picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerEntry {
    Pool(PoolSummary),
    Library(LibraryScript),
}

impl PickerEntry {
    pub fn key_suffix(&self) -> String {
        match self {
            Self::Pool(p) => format!("pool-{}", &p.hash[..12.min(p.hash.len())]),
            Self::Library(l) => l.id.0.to_string(),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Pool(p) => format!("{}.funscript", p.original_name),
            Self::Library(l) => format!("{}.funscript", l.name),
        }
    }
}

pub struct Session {
    pub item: Option<ItemId>,
    pub load: Load,
    pub active: Option<Active>,
    pub panel_open: bool,
    pub picker: Option<Vec<PickerEntry>>,
    /// A choice is stored for this video, even one that failed to load; offers Clear.
    pub has_choice: bool,
    generation: u64,
    save_due: Option<f64>,
    /// Re-resolve on the next poll (a choice was just saved).
    reload: bool,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            item: None,
            load: Load::Idle,
            active: None,
            panel_open: false,
            picker: None,
            has_choice: false,
            generation: 0,
            save_due: None,
            reload: false,
        }
    }
}

thread_local! {
    static SESSION: RefCell<Session> = RefCell::new(Session::default());
}

pub fn with_session<R>(f: impl FnOnce(&mut Session) -> R) -> R {
    SESSION.with(|s| f(&mut s.borrow_mut()))
}

enum Event {
    Resolved(ItemId, u64, Box<matching::Lookup>),
    Picker(Vec<PickerEntry>),
    Reload,
    Notice(String),
}

static INBOX: Mutex<Vec<Event>> = Mutex::new(Vec::new());

fn push(event: Event, wake: Option<rune::Waker>) {
    INBOX.lock().unwrap_or_else(|e| e.into_inner()).push(event);
    if let Some(wake) = wake {
        wake();
    }
}

// ---------------------------------------------------------------------------
// Matching environment backed by the live library
// ---------------------------------------------------------------------------

struct LibEnv {
    lib: Arc<LiveLibrary>,
    item: ItemId,
    video: Option<PathBuf>,
    locked_folders: Vec<FolderId>,
}

fn folder_scripts_excluding_locked(
    db_path: &std::path::Path,
    item: ItemId,
    locked_folders: &[FolderId],
) -> Vec<LibraryScript> {
    let Ok(db) = phoenix_db::PhoenixDb::open_reader(db_path) else {
        return Vec::new();
    };
    funscripts_in_video_folders_excluding_folders(db.conn(), item, locked_folders)
        .unwrap_or_default()
}

fn search_picker_entries_excluding_locked(
    db_path: &std::path::Path,
    needle: &str,
    limit: usize,
    locked_folders: &[FolderId],
) -> Vec<PickerEntry> {
    let Ok(db) = phoenix_db::PhoenixDb::open_reader(db_path) else {
        return Vec::new();
    };
    let mut out: Vec<PickerEntry> =
        search_pool_funscripts_excluding_folders(db.conn(), needle, limit, locked_folders)
            .unwrap_or_default()
            .into_iter()
            .map(PickerEntry::Pool)
            .collect();
    if out.len() < limit {
        let remaining = limit - out.len();
        let legacy = search_library_funscripts_excluding_folders(
            db.conn(),
            needle,
            remaining,
            locked_folders,
        )
        .unwrap_or_default();
        out.extend(legacy.into_iter().map(PickerEntry::Library));
    }
    out
}

#[cfg(test)]
fn search_picker_scripts_excluding_locked(
    db_path: &std::path::Path,
    needle: &str,
    limit: usize,
    locked_folders: &[FolderId],
) -> Vec<LibraryScript> {
    let Ok(db) = phoenix_db::PhoenixDb::open_reader(db_path) else {
        return Vec::new();
    };
    search_library_funscripts_excluding_folders(db.conn(), needle, limit, locked_folders)
        .unwrap_or_default()
}

impl matching::Env for LibEnv {
    fn data_dir(&self) -> &std::path::Path {
        self.lib.data_dir()
    }

    fn link(&self) -> Option<FunscriptLink> {
        self.lib.funscript_link(self.item).ok().flatten()
    }

    fn video_dir(&self) -> Option<&std::path::Path> {
        self.video.as_deref()?.parent()
    }

    fn sidecar_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = self.lib.info_dirs_for_item(self.item);
        if let Some(parent) = self.video_dir()
            && !dirs.iter().any(|d| d == parent)
        {
            dirs.push(parent.to_path_buf());
        }
        dirs
    }

    fn folder_scripts(&self) -> Vec<LibraryScript> {
        folder_scripts_excluding_locked(&self.lib.db_path, self.item, &self.locked_folders)
    }

    fn library_path(&self, id: ItemId) -> Option<PathBuf> {
        self.lib.resolve_original_for_item(id)
    }
}

fn start_resolve(state: &DesktopState, item: ItemId, generation: u64) {
    let Some(lib) = state.live_library.clone() else {
        with_session(|s| s.load = Load::NoScript);
        return;
    };
    let video = state.viewer_original_path(item);
    let wake = state.waker.clone();
    let locked_folders = state.locked_folder_ids_set();
    let stems = matching::video_stems(
        state.store.get_by_id(item).map(|i| i.name.as_str()),
        video.as_deref(),
    );
    std::thread::spawn(move || {
        let env = LibEnv {
            lib,
            item,
            video,
            locked_folders,
        };
        let found = matching::lookup(&env, &stems);
        push(Event::Resolved(item, generation, Box::new(found)), wake);
    });
}

// ---------------------------------------------------------------------------
// Poll hook
// ---------------------------------------------------------------------------

/// Runs from the poll hook each tick (cheap when the plugin is off or no video is open): starts the
/// script lookup when a video opens, adopts its result, feeds the player's position to the devices and
/// stops them when the viewer leaves the video. Returns `true` when the UI should repaint.
pub fn poll(state: &mut DesktopState, now_s: f64) -> bool {
    let plugin_on = enabled(state);
    automatch::sync_runtime_state(
        plugin_on && !state.is_read_only(),
        state.live_library.as_ref().map(|l| l.db_path.as_path()),
    );
    watch::sync(
        plugin_on,
        state.is_read_only(),
        state.live_library.as_ref(),
        state.waker.clone(),
    );
    if plugin_on
        && state.runner_panel.as_deref() == Some(PLUGIN_ID)
        && let Some(lib) = state.live_library.as_ref()
    {
        automatch::request_stats_refresh(lib, &state.locked_folder_ids_set(), state.waker.clone());
    }
    let probe = if plugin_on {
        crate::viewer::funscript_probe(state)
    } else {
        None
    };
    let mut changed = false;

    let (previous, reload) = with_session(|s| (s.item, std::mem::take(&mut s.reload)));
    let current = probe.map(|(id, _)| id);
    if previous != current || (reload && current.is_some()) {
        if previous != current {
            // Leaving a video (or the viewer): stop everything before anything else.
            if let Some(engine) = engine::existing() {
                engine.stop_all();
                engine.unload();
            }
            with_session(|s| {
                let open = s.panel_open && current.is_some();
                *s = Session::default();
                s.panel_open = open;
            });
        }
        let generation = with_session(|s| {
            s.item = current;
            s.generation += 1;
            s.load = if current.is_some() {
                Load::Resolving
            } else {
                Load::Idle
            };
            s.generation
        });
        if let Some(id) = current {
            start_resolve(state, id, generation);
        }
        changed = true;
    }

    let events: Vec<Event> = std::mem::take(&mut *INBOX.lock().unwrap_or_else(|e| e.into_inner()));
    for event in events {
        changed = true;
        match event {
            Event::Resolved(item, generation, found) => {
                let fresh = with_session(|s| s.item == Some(item) && s.generation == generation);
                if !fresh {
                    continue;
                }
                let matching::Lookup { has_choice, result } = *found;
                with_session(|s| s.has_choice = has_choice);
                match result {
                    Ok(Some(r)) => adopt(state, r),
                    Ok(None) => {
                        if let Some(engine) = engine::existing() {
                            engine.unload();
                        }
                        with_session(|s| {
                            s.active = None;
                            s.load = Load::NoScript;
                        });
                    }
                    Err(message) => {
                        if let Some(engine) = engine::existing() {
                            engine.unload();
                        }
                        with_session(|s| {
                            s.active = None;
                            s.load = Load::Error(message);
                        });
                    }
                }
            }
            Event::Picker(list) => with_session(|s| s.picker = Some(list)),
            Event::Reload => with_session(|s| s.reload = true),
            Event::Notice(text) => state.status_toast = Some(text),
        }
    }

    // Feed the player's position to the devices.
    if let Some((_, pos_ms, rate, playing)) = crate::viewer::funscript_sample(state)
        && with_session(|s| s.active.is_some())
        && let Some(engine) = engine::existing()
    {
        engine.sample(Sample {
            video_ms: pos_ms as i64,
            rate,
            playing,
        });
    }

    // Save a tuned offset / invert after a quiet moment.
    let due = with_session(|s| match s.save_due {
        Some(t) if now_s >= t => {
            s.save_due = None;
            s.item
                .zip(s.active.as_ref().map(|a| (a.offset_ms, a.user_invert)))
        }
        _ => None,
    });
    if let Some((item, (offset, invert))) = due
        && !state.is_read_only()
        && let Some(lib) = state.live_library.clone()
    {
        std::thread::spawn(move || {
            let _ = lib.set_funscript_settings(item, offset, invert);
        });
    }
    changed
}

fn adopt(state: &DesktopState, r: matching::Resolved) {
    let axes: Vec<(String, usize)> = std::iter::once((
        phoenix_media::funscript::MAIN_AXIS.to_string(),
        r.main.actions.len(),
    ))
    .chain(r.axes.iter().map(|(k, v)| (k.clone(), v.actions.len())))
    .collect();
    let active = Active {
        name: r.name,
        origin: r.origin,
        source: r.source,
        script: Arc::new(r.main),
        axes,
        offset_ms: r.offset_ms.clamp(-MAX_OFFSET_MS, MAX_OFFSET_MS),
        user_invert: r.inverted,
        heat: RefCell::new((0, Vec::new())),
    };
    let loaded = active.loaded();
    engine::engine(state.waker.clone()).load(&loaded);
    with_session(|s| {
        s.active = Some(active);
        s.load = Load::Ready;
    });
}

// ---------------------------------------------------------------------------
// Actions from the panel
// ---------------------------------------------------------------------------

/// Stops every device now (panel button, viewer close, plugin off).
pub fn stop_all_devices() {
    if let Some(engine) = engine::existing() {
        engine.stop_all();
    }
}

/// Ends the engine at app exit, stopping the devices, watched script folder, and matcher first.
pub fn shutdown() {
    watch::stop();
    automatch::cancel_running();
    engine::shutdown();
}

fn current_item() -> Option<ItemId> {
    with_session(|s| s.item)
}

fn spawn_link_write(
    state: &mut DesktopState,
    write: impl FnOnce(&LiveLibrary, ItemId) -> phoenix_core::Result<()> + Send + 'static,
) {
    if state.reject_if_read_only("save funscript settings") {
        return;
    }
    let (Some(lib), Some(item)) = (state.live_library.clone(), current_item()) else {
        return;
    };
    let wake = state.waker.clone();
    std::thread::spawn(move || match write(&lib, item) {
        Ok(()) => push(Event::Reload, wake),
        Err(e) => push(
            Event::Notice(format!("Could not save the funscript choice: {e}")),
            wake,
        ),
    });
}

/// Choose a funscript file from anywhere on disk for the current video.
pub fn begin_load_file(state: &mut DesktopState, tx: &mut rune::Tx) {
    if state.reject_if_read_only("load a funscript") {
        return;
    }
    let options = rune::FileDialogOptions {
        title: "Load funscript".to_string(),
        ..rune::FileDialogOptions::default()
    }
    .filter("Funscript", &["funscript", "json"]);
    tx.open_file(options, |s: &mut DesktopState, result, _tx| match result {
        Ok(Some(path)) => {
            let name = path.file_name().map_or_else(
                || "funscript".to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            let target = LinkTarget::File(path.to_string_lossy().into_owned());
            spawn_link_write(s, move |lib, item| {
                lib.set_funscript_target(item, &target, &name)
            });
        }
        Ok(None) => {}
        Err(_) => s.status_toast = Some("No file dialog is available on this system".to_string()),
    });
}

/// Opens or closes the list of scripts in the invisible funscript pool.
pub fn toggle_picker(state: &DesktopState) {
    let open = with_session(|s| {
        if s.picker.is_some() {
            s.picker = None;
            false
        } else {
            true
        }
    });
    if !open {
        return;
    }
    let Some(lib) = state.live_library.clone() else {
        return;
    };
    let locked_folders = state.locked_folder_ids_set();
    let wake = state.waker.clone();
    std::thread::spawn(move || {
        let list =
            search_picker_entries_excluding_locked(&lib.db_path, "", PICKER_LIMIT, &locked_folders);
        push(Event::Picker(list), wake);
    });
}

/// Chooses a funscript from the script pool (or legacy library item) for the current video.
pub fn pick_script_entry(state: &mut DesktopState, entry: PickerEntry) {
    with_session(|s| s.picker = None);
    match entry {
        PickerEntry::Pool(pool_item) => {
            let display = format!("{}.funscript", pool_item.original_name);
            let target = LinkTarget::Pool(pool_item.hash);
            spawn_link_write(state, move |lib, item| {
                lib.set_funscript_target(item, &target, &display)
            });
        }
        PickerEntry::Library(script) => {
            spawn_link_write(state, move |lib, item| {
                lib.set_funscript_target(
                    item,
                    &LinkTarget::Library(script.id),
                    &format!("{}.funscript", script.name),
                )
            });
        }
    }
}

/// RunnerPanel action: pick `.funscript` or `.zip` files and ingest them into `funscript_pool`.
pub fn begin_import_scripts(state: &mut DesktopState, tx: &mut rune::Tx) {
    if state.reject_if_read_only("import funscripts") {
        return;
    }
    if state.live_library.is_none() {
        state.status_toast = Some("Open a Suzaku library first".to_string());
        return;
    }
    let options = rune::FileDialogOptions {
        title: "Import Funscripts or ZIP Packs".to_string(),
        ..rune::FileDialogOptions::default()
    }
    .filter("Funscript / ZIP", &["funscript", "zip"]);
    tx.open_files(options, |s: &mut DesktopState, result, _tx| match result {
        Ok(Some(paths)) if !paths.is_empty() => spawn_pool_ingest(s, paths),
        Ok(_) => {}
        Err(_) => s.status_toast = Some("No file dialog is available on this system".to_string()),
    });
}

/// RunnerPanel action: pick a folder of `.funscript` / `.zip` files and ingest them into `funscript_pool`.
pub fn begin_import_script_folder(state: &mut DesktopState, tx: &mut rune::Tx) {
    if state.reject_if_read_only("import funscripts") {
        return;
    }
    if state.live_library.is_none() {
        state.status_toast = Some("Open a Suzaku library first".to_string());
        return;
    }
    let options = rune::FileDialogOptions {
        title: "Import Funscript Folder".to_string(),
        ..rune::FileDialogOptions::default()
    };
    tx.open_folder(options, |s: &mut DesktopState, result, _tx| match result {
        Ok(Some(path)) => spawn_pool_ingest(s, vec![path]),
        Ok(None) => {}
        Err(_) => s.status_toast = Some("No folder dialog is available on this system".to_string()),
    });
}

fn spawn_pool_ingest(state: &mut DesktopState, paths: Vec<PathBuf>) {
    if state.reject_if_read_only("import funscripts") {
        return;
    }
    let Some(lib) = state.live_library.clone() else {
        return;
    };
    automatch::sync_runtime_state(
        enabled(state) && !state.is_read_only(),
        Some(lib.db_path.as_path()),
    );
    let wake = state.waker.clone();
    std::thread::spawn(move || {
        let report = pool::ingest_paths(&lib, &paths);
        let msg = if report.scripts_added > 0 {
            format!(
                "Added {} funscript(s) to pool — matching…",
                report.scripts_added
            )
        } else if report.scripts_existing > 0 {
            format!("{} script(s) already in pool", report.scripts_existing)
        } else if !report.errors.is_empty() {
            format!("Could not import funscripts: {}", report.errors[0])
        } else {
            "No funscript files found".to_string()
        };
        push(Event::Notice(msg), wake.clone());
        automatch::trigger_background_scan_if_active(lib, Vec::new(), wake);
    });
}

/// RunnerPanel action: manually trigger a background scan & match pass.
pub fn trigger_rescan(state: &mut DesktopState) {
    if state.reject_if_read_only("scan and match funscripts") {
        return;
    }
    let Some(lib) = state.live_library.clone() else {
        state.status_toast = Some("Open a Suzaku library first".to_string());
        return;
    };
    automatch::trigger_background_scan(lib, Vec::new(), state.waker.clone());
}

/// RunnerPanel action: choose a Watched Script Folder.
pub fn pick_watch_folder(_state: &mut DesktopState, tx: &mut rune::Tx) {
    let options = rune::FileDialogOptions {
        title: "Choose Watched Funscript Folder".to_string(),
        ..rune::FileDialogOptions::default()
    };
    tx.open_folder(options, |s: &mut DesktopState, result, _tx| match result {
        Ok(Some(path)) => {
            if let Some(lib) = s.live_library.as_ref()
                && (crate::auto_import::paths_overlap(&path, lib.data_dir())
                    || lib
                        .library_root
                        .as_deref()
                        .is_some_and(|root| crate::auto_import::paths_overlap(&path, root)))
            {
                s.status_toast =
                    Some("Watched script folder must be outside the Suzaku library.".to_string());
                return;
            }
            let mut next = settings::get();
            next.watch_folder = path.to_string_lossy().into_owned();
            settings::set(next);
            watch::sync(
                enabled(s),
                s.is_read_only(),
                s.live_library.as_ref(),
                s.waker.clone(),
            );
        }
        Ok(None) => {}
        Err(_) => s.status_toast = Some("No folder dialog is available on this system".to_string()),
    });
}

/// RunnerPanel action: clear the Watched Script Folder.
pub fn clear_watch_folder(state: &mut DesktopState) {
    let mut next = settings::get();
    next.watch_folder.clear();
    settings::set(next);
    watch::stop();
    let _ = state;
}

/// RunnerPanel action: toggle `remove_source_after_import`.
pub fn toggle_remove_source_after_import(state: &mut DesktopState) {
    let mut next = settings::get();
    next.remove_source_after_import = !next.remove_source_after_import;
    settings::set(next);
    watch::sync(
        enabled(state),
        state.is_read_only(),
        state.live_library.as_ref(),
        state.waker.clone(),
    );
}

/// RunnerPanel action: apply a queued review proposal.
pub fn apply_review(state: &mut DesktopState, proposal_id: i64) {
    if state.reject_if_read_only("apply funscript match") {
        return;
    }
    let Some(lib) = state.live_library.clone() else {
        return;
    };
    automatch::sync_runtime_state(
        enabled(state) && !state.is_read_only(),
        Some(lib.db_path.as_path()),
    );
    let expected_epoch = automatch::current_epoch();
    let wake = state.waker.clone();
    std::thread::spawn(
        move || match automatch::apply_review_proposal(&lib, proposal_id) {
            Ok(()) => {
                automatch::refresh_stats(&lib, expected_epoch);
                push(Event::Reload, wake.clone());
                push(Event::Notice("Applied funscript match".to_string()), wake);
            }
            Err(e) => push(Event::Notice(format!("Could not apply match: {e}")), wake),
        },
    );
}

/// RunnerPanel action: dismiss a queued review proposal.
pub fn dismiss_review(state: &mut DesktopState, proposal_id: i64) {
    if state.reject_if_read_only("dismiss funscript proposal") {
        return;
    }
    let Some(lib) = state.live_library.clone() else {
        return;
    };
    automatch::sync_runtime_state(
        enabled(state) && !state.is_read_only(),
        Some(lib.db_path.as_path()),
    );
    let expected_epoch = automatch::current_epoch();
    let wake = state.waker.clone();
    std::thread::spawn(move || {
        let _ = lib.delete_funscript_review_proposal(proposal_id);
        automatch::refresh_stats(&lib, expected_epoch);
        if let Some(w) = wake {
            w();
        }
    });
}

/// Back to automatic matching.
pub fn clear_choice(state: &mut DesktopState) {
    spawn_link_write(state, |lib, item| lib.clear_funscript_target(item));
}

/// Nudges the sync offset by `delta_ms` (`None` resets it to zero) and re-times the devices.
pub fn nudge_offset(now_s: f64, delta_ms: Option<i32>) {
    let loaded = with_session(|s| {
        let a = s.active.as_mut()?;
        a.offset_ms = delta_ms.map_or(0, |d| {
            (a.offset_ms + d).clamp(-MAX_OFFSET_MS, MAX_OFFSET_MS)
        });
        s.save_due = Some(now_s + SAVE_DELAY_S);
        Some(i64::from(a.offset_ms))
    });
    if let (Some(offset), Some(engine)) = (loaded, engine::existing()) {
        engine.offset(offset);
    }
}

/// Flips the user's invert toggle; the script is re-sent to the devices.
pub fn toggle_invert(state: &DesktopState, now_s: f64) {
    let loaded = with_session(|s| {
        let a = s.active.as_mut()?;
        a.user_invert = !a.user_invert;
        s.save_due = Some(now_s + SAVE_DELAY_S);
        Some(a.loaded())
    });
    if let Some(loaded) = loaded {
        engine::engine(state.waker.clone()).load(&loaded);
    }
}

/// A synthetic script and an open panel for `--snap` scenes.
pub fn scene(state: &DesktopState) {
    let Some(item) = state.selected_item else {
        return;
    };
    // A wave that speeds up, so the heatmap and graph show every colour.
    let actions: Vec<serde_json::Value> = (0..170)
        .map(|i| {
            let at = i * 100;
            let pos = if i % 2 == 0 {
                8
            } else {
                20 + (i * 59 / 170).min(78)
            };
            serde_json::json!({ "at": at, "pos": pos })
        })
        .collect();
    let bytes = serde_json::to_vec(&serde_json::json!({ "actions": actions })).unwrap_or_default();
    let Ok(script) = phoenix_media::funscript::parse(&bytes) else {
        return;
    };
    with_session(|s| {
        *s = Session::default();
        s.item = Some(item);
        s.load = Load::Ready;
        s.panel_open = true;
        s.active = Some(Active {
            name: "kyoto_lantern-row_006.funscript".to_string(),
            origin: "D:\\Videos\\Kyoto".to_string(),
            source: Source::Sidecar,
            script: Arc::new(script),
            axes: vec![("main".to_string(), 170), ("roll".to_string(), 90)],
            offset_ms: -120,
            user_invert: false,
            heat: RefCell::new((0, Vec::new())),
        });
    });
}

pub fn engine_status() -> engine::Status {
    engine::existing()
        .map(engine::Engine::status)
        .unwrap_or_default()
}

/// Connects the Handy with the saved Application ID and connection key.
pub fn connect_handy(state: &DesktopState) {
    let engine = engine::engine(state.waker.clone());
    engine.send_handy(engine::Cmd::Connect);
    sync_loaded_to(engine);
}

pub fn disconnect_handy(state: &DesktopState) {
    engine::engine(state.waker.clone()).send_handy(engine::Cmd::Disconnect);
}

pub fn connect_intiface(state: &DesktopState) {
    let engine = engine::engine(state.waker.clone());
    engine.send_intiface(engine::Cmd::Connect);
    sync_loaded_to(engine);
}

pub fn disconnect_intiface(state: &DesktopState) {
    engine::engine(state.waker.clone()).send_intiface(engine::Cmd::Disconnect);
}

/// Makes sure a backend that just connected knows the current script (it may have been loaded
/// before the engine existed or before the connection).
fn sync_loaded_to(engine: &engine::Engine) {
    if let Some(loaded) = with_session(|s| s.active.as_ref().map(Active::loaded)) {
        engine.load(&loaded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn funscript_requires_installed_and_enabled_plugin() {
        let mut state = DesktopState::default();
        // Not installed -> disabled even if mentioned in preferences.
        assert!(!enabled(&state));
        state.prefs.enabled_plugins.push(PLUGIN_ID.to_string());
        assert!(!enabled(&state));

        // Installed on disk -> opt-in (off until enabled).
        state.prefs.enabled_plugins.clear();
        let _guard = crate::plugins::TestPluginsGuard::install(&[PLUGIN_ID]);
        assert!(!enabled(&state));

        // Explicitly enabled -> active; disabled -> inactive.
        crate::plugins::set_plugin_enabled(&mut state, PLUGIN_ID, true);
        assert!(enabled(&state));
        crate::plugins::set_plugin_enabled(&mut state, PLUGIN_ID, false);
        assert!(!enabled(&state));
    }

    #[test]
    fn desktop_funscript_queries_exclude_locked_folders_before_limit() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("funscript-locks.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            let conn = db.conn();
            conn.execute_batch(
                "INSERT INTO folders (id, name, sort_order, modified_at_ms) VALUES (1, 'Shared', 0, 1);
                 INSERT INTO folders (id, name, sort_order, modified_at_ms) VALUES (2, 'Vault', 1, 1);
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                   VALUES (1, 'VID0000000001', 'clip', 'mp4', 'video', 1, 1);
                 INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 1, 0);
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                   VALUES (2, 'FS00000000002', 'clip', 'funscript', 'other', 1, 1);
                 INSERT INTO item_folders (item_id, folder_id, position) VALUES (2, 1, 1);",
            )
            .unwrap();
            // Insert 205 newer locked funscripts so both LIMIT 40 (picker) and LIMIT 200
            // (same-folder resolver) would drop item 2 if filtering happened after LIMIT.
            for id in 3..=207u32 {
                conn.execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                     VALUES (?1, ?2, ?3, 'funscript', 'other', ?1, ?1)",
                    rusqlite::params![id, format!("FSLOCK{id:07}"), format!("locked_{id}")],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, 1, ?1)",
                    [id],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, 2, ?1)",
                    [id],
                )
                .unwrap();
            }
        }

        let picker =
            search_picker_scripts_excluding_locked(&db_path, "", PICKER_LIMIT, &[FolderId(2)]);
        assert_eq!(picker.len(), 1);
        assert_eq!(picker[0].id, ItemId(2));

        let in_folder = folder_scripts_excluding_locked(&db_path, ItemId(1), &[FolderId(2)]);
        assert_eq!(in_folder.len(), 1);
        assert_eq!(in_folder[0].id, ItemId(2));
    }
}
