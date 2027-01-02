//! Password lock: a screen lock for the Suzaku window.
//!
//! Only a salted argon2id hash (PHC string) is stored, in `desktop_settings.json`. While locked,
//! the whole window is replaced by the lock screen, every key shortcut, drop and app-control
//! command is refused, and video playback is stopped. It protects against someone walking up to
//! an unattended window; it does not encrypt the library files on disk. It is a window lock
//! only: the daemon's HTTP routes, mobile pairing, MCP and Auto-Import keep running, and deleting
//! `desktop_settings.json` removes the lock.
//!
//! Hashing and verifying run on a worker thread (argon2 is deliberately slow, especially in
//! debug builds) and are delivered through [`LockRuntime::job`], drained from `on_poll`.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use rune::{Align, Color, Cx, El, Key, KeyEvent, TextEdit, col, el, icon, row, text, text_input};

use crate::assets;
use crate::state::{DesktopPreferences, DesktopState, SettingsTab};
use crate::theme as ui;
use crate::theme::{PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_MICRO, TYPE_SUBHEAD, TYPE_TITLE, rgba};

/// Shortest accepted password.
pub const MIN_PASSWORD_LEN: usize = 4;

/// argon2id cost used for new hashes: OWASP's minimum profile (19 MiB, 2 passes, 1 lane).
/// Verification reads the cost back from the stored PHC string, so changing this never
/// invalidates an existing password.
pub fn production_params() -> Params {
    Params::new(19 * 1024, 2, 1, None).expect("static argon2 params are valid")
}

/// Largest memory cost (KiB) accepted from a stored hash: 256 MiB, well above the 19 MiB we write.
#[cfg(test)]
const MAX_STORED_M_COST_KIB: u32 = phoenix_core::folder_lock::FOLDER_ARGON2_MAX_M_COST_KIB;
/// Smallest memory cost (KiB) accepted from a stored hash: a hand-written hash with a trivial
/// cost would make the lock worthless. Tests hash with a tiny cost to stay fast.
const MIN_STORED_M_COST_KIB: u32 = if cfg!(test) {
    8
} else {
    phoenix_core::folder_lock::FOLDER_ARGON2_MIN_M_COST_KIB
};
/// Fewest passes accepted from a stored hash.
const MIN_STORED_T_COST: u32 = if cfg!(test) { 1 } else { 2 };

/// Whether a stored hash's cost lies between `min_m` KiB / `min_t` passes and the upper limits.
fn stored_cost_in_bounds(p: &Params, min_m: u32, min_t: u32) -> bool {
    phoenix_core::folder_lock::argon2_params_in_bounds(p, min_m, min_t)
}

/// Hashes `password` with a fresh random salt. Returns the `$argon2id$…` PHC string.
pub fn hash_password(password: &str, params: Params) -> Result<String, String> {
    let mut salt_bytes = [0u8; 16];
    getrandom::fill(&mut salt_bytes).map_err(|e| format!("no system randomness: {e}"))?;
    let salt = SaltString::encode_b64(&salt_bytes).map_err(|e| e.to_string())?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    argon2
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| e.to_string())
}

/// Whether `password` matches the stored PHC `hash`.
pub fn verify_password(hash: &str, password: &str) -> bool {
    check_password(hash, password) == PasswordCheck::Match
}

/// The outcome of checking a password against the stored hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordCheck {
    Match,
    Wrong,
    /// The stored hash cannot be used at all: not a PHC string, or a cost outside what this
    /// build accepts. That is a lost lock, not a wrong password.
    Unusable,
}

/// [`verify_password`] that tells an unusable stored hash from a wrong password.
pub fn check_password(hash: &str, password: &str) -> PasswordCheck {
    let Ok(parsed) = PasswordHash::new(hash) else {
        return PasswordCheck::Unusable;
    };
    // The cost comes from the settings file: a hand-edited or hostile value must not make an
    // unlock attempt allocate gigabytes or spin for minutes.
    match Params::try_from(&parsed) {
        Ok(p) if stored_cost_in_bounds(&p, MIN_STORED_M_COST_KIB, MIN_STORED_T_COST) => {}
        _ => return PasswordCheck::Unusable,
    }
    if Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
    {
        PasswordCheck::Match
    } else {
        PasswordCheck::Wrong
    }
}

const UNUSABLE_HASH_MESSAGE: &str = "The saved password cannot be checked (unsupported or damaged). To remove the lock, delete the \"lock\" entry from desktop_settings.json.";

/// What a finished worker job reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockJobResult {
    /// An unlock attempt: whether the password matched.
    Unlock(bool),
    /// The stored hash cannot be used (see [`PasswordCheck::Unusable`]).
    Unusable,
    /// The worker panicked: nothing was checked.
    Failed,
    /// A new hash is ready to store (set or change).
    NewHash(Result<String, String>),
    /// The current password was checked before removing / changing it.
    CurrentChecked { ok: bool, then: AfterCheck },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterCheck {
    Remove,
    /// The current password was wrong while changing to a new one.
    Change,
}

/// Non-persisted lock state.
#[derive(Clone, Default)]
pub struct LockRuntime {
    pub locked: bool,
    pub busy: bool,
    pub entry: TextEdit,
    pub error: Option<String>,
    pub new_password: TextEdit,
    pub confirm_password: TextEdit,
    pub current_password: TextEdit,
    pub setup_error: Option<String>,
    job: Arc<Mutex<Option<LockJobResult>>>,
    /// Cost used for new hashes; tests lower it so they stay fast.
    pub params_override: Option<(u32, u32)>,
    /// Notices from launch or background events that the lock screen (or an earlier notice)
    /// covered; replayed in FIFO order once the window is unlocked and the current toast clears.
    pub pending_notices: VecDeque<String>,
    /// The settings file the password is stored in, when it is not the default one (tests).
    pub settings_path_override: Option<std::path::PathBuf>,
}

impl LockRuntime {
    fn params(&self) -> Params {
        match self.params_override {
            Some((m_kib, t)) => Params::new(m_kib, t, 1, None).expect("valid test params"),
            None => production_params(),
        }
    }
}

impl DesktopState {
    fn lock_settings_path(&self) -> Option<std::path::PathBuf> {
        self.lock
            .settings_path_override
            .clone()
            .or_else(DesktopPreferences::settings_path)
    }

    /// Why the password cannot be set, changed or removed right now: the settings file could
    /// not be read at launch, so saves are refused and a "Password saved" would be a lie.
    pub fn password_changes_blocked(&self) -> Option<String> {
        let path = self.lock_settings_path()?;
        crate::prefs_lenient::saves_blocked_for_good(&path).then(|| {
            "The settings file could not be read, so Suzaku is not saving settings this session \
             and a password would not be stored. Fix or move the file, then use \
             \"Retry reading settings\"."
                .to_string()
        })
    }

    /// Reads the settings file again after the user fixed it. Unblocks saving when it now
    /// reads; otherwise the block (and the reason) stays.
    pub fn retry_settings_read(&mut self) {
        let Some(path) = self.lock_settings_path() else {
            return;
        };
        crate::prefs_lenient::unblock_all(&path);
        let (prefs, notes) = DesktopPreferences::load_with_notes(&path);
        self.status_toast_filter = None;
        if crate::prefs_lenient::saves_blocked(&path) {
            self.status_toast =
                Some("The settings file still cannot be read. Nothing was changed.".to_string());
            return;
        }
        self.apply_loaded_prefs(prefs);
        self.status_toast = Some(if notes.is_empty() {
            "Settings read again".to_string()
        } else {
            notes.join(" ")
        });
    }

    /// Writes the settings; `false` when they were not stored (saves blocked or the write
    /// failed).
    fn save_prefs_checked(&self) -> bool {
        match self.lock_settings_path() {
            Some(path) => self.prefs.save_to(&path),
            None => true,
        }
    }

    pub fn has_password(&self) -> bool {
        self.prefs.lock.password_hash.is_some()
    }

    /// Whether the lock screen currently hides the app.
    pub fn is_locked(&self) -> bool {
        self.lock.locked
    }

    /// Locks at launch when a password is set.
    pub fn lock_at_launch(&mut self) {
        if self.has_password() {
            self.engage_lock();
        }
    }

    /// Shows a launch or update notice immediately when unlocked and idle, or queues it in FIFO
    /// order behind the lock screen (or an already-visible toast) so earlier alerts are never
    /// overwritten.
    pub fn show_launch_notice(&mut self, notice: String) {
        if self.lock.locked || self.status_toast.is_some() {
            self.lock.pending_notices.push_back(notice);
        } else {
            if let Some(p) = self.library_preparing.as_mut() {
                // The only toast that survives the library's install.
                p.notice = Some(notice.clone());
            }
            self.status_toast_filter = None;
            self.status_toast = Some(notice);
        }
    }

    /// Shows the next queued notice when unlocked and no toast is currently displayed.
    pub(crate) fn show_next_pending_notice(&mut self) -> bool {
        if self.lock.locked || self.status_toast.is_some() {
            return false;
        }
        let Some(notice) = self.lock.pending_notices.pop_front() else {
            return false;
        };
        if let Some(p) = self.library_preparing.as_mut() {
            p.notice = Some(notice.clone());
        }
        self.status_toast_filter = None;
        self.status_toast = Some(notice);
        true
    }

    /// `Lock Now`: locks when a password is set, otherwise sends the user to Preferences →
    /// Password instead of doing nothing.
    pub fn lock_now(&mut self) {
        if self.has_password() {
            self.engage_lock();
        } else {
            self.open_settings(SettingsTab::Password);
            self.status_toast_filter = None;
            self.status_toast = Some("Set a password first to use Lock Now".to_string());
        }
    }

    #[cfg(test)]
    pub(crate) fn engage_lock_for_tests(&mut self) {
        self.engage_lock();
    }

    fn engage_lock(&mut self) {
        crate::grid::cancel_copy_image(self);
        self.cancel_active_board_drag();
        self.cancel_board_crop();
        self.clear_ai_confirmations();
        self.board.clear_selection();
        self.board.close_popovers();
        self.lock.locked = true;
        self.popup = None;
        self.detached_popup = None;
        // `lock.busy` is left alone: a password job still running (a change in flight) owns the
        // single result slot, and starting an unlock check beside it would overwrite one of
        // the two results (the new password would be dropped). The lock screen shows "Checking…"
        // until the job lands.
        self.lock.error = None;
        self.lock.entry = TextEdit::default();
        // A half-typed shortcut capture must not survive: it would swallow the first password
        // characters and save them, in plain text, as a binding. Same for the Actions editor's.
        self.capturing_shortcut = None;
        if let Some(draft) = self.actions.editor.as_mut() {
            draft.capturing_shortcut = false;
        }
        // Nothing may stay visible or audible behind the lock screen. Every open overlay closes
        // through its own path (Preferences saves its changes on the way out).
        // An unsaved Actions draft is hidden, not discarded: it is back after the unlock.
        self.suspend_actions_panel();
        for overlay in self.open_overlays() {
            self.close_overlay(overlay);
        }
        self.settings_open = false;
        self.command_palette_open = false;
        self.filter_popover_open = false;
        self.crumb_popover_open = false;
        self.plugin_toolbar_menu_open = false;
        self.runner_popover_open = false;
        self.close_runner_panel();
        self.library_switcher_open = false;
        self.pairing_modal_open = false;
        self.smart_folder_editor_open = false;
        self.smart_folder_editing_id = None;
        self.smart_folder_clear_confirm = false;
        self.unlocked_folders.clear();
        self.folder_unlock_input.clear();
        self.folder_unlock_edit = TextEdit::default();
        self.folder_unlock_error = None;
        self.search_autocomplete_open = false;
        self.search_focused = false;
        self.auto_filing.preview = None;
        self.dialog = None;
        self.dialog_text.clear();
        self.dialog_edit = TextEdit::default();
        self.board.dialog_note_target = None;
        self.status_toast = None;
        self.status_toast_filter = None;
        self.toast_reveal_path = None;
        self.app_menu = Default::default();
        // Share the full folder-relock cleanup routine so App Lock -> Unlock never leaves
        // re-locked vault items, selection, inspector metadata, duplicate groups, or covers on screen.
        self.finish_folder_relock();
        self.purge_board_item_cache();
        if self.click_through || crate::window_pin::is_click_through() {
            let res = crate::window_pin::apply_click_through(false);
            if !matches!(res, crate::window_pin::OverlayApplyResult::Failed(_)) {
                self.click_through = false;
            }
        }
        self.sync_tray_menu();
    }

    fn spawn_lock_job(&mut self, work: impl FnOnce() -> LockJobResult + Send + 'static) {
        self.lock.busy = true;
        let slot = Arc::clone(&self.lock.job);
        let waker = self.waker.clone();
        let spawned = std::thread::Builder::new()
            .name("suzaku-lock".into())
            .spawn(move || {
                // A panic must still end "Checking…": without a result the screen waits forever.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                    .unwrap_or(LockJobResult::Failed);
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(result);
                }
                if let Some(waker) = waker {
                    waker();
                }
            });
        if spawned.is_err() {
            self.lock.busy = false;
            self.lock.error = Some("Could not start the password check".to_string());
        }
    }

    /// Checks the entered password off-thread; `drain_lock_job` finishes the unlock.
    pub fn submit_unlock(&mut self) {
        if self.lock.busy || !self.lock.locked {
            return;
        }
        let Some(hash) = self.prefs.lock.password_hash.clone() else {
            // No password configured any more: nothing to guard.
            self.lock.locked = false;
            self.flush_auto_filing_after_unlock();
            self.refresh_board_visible_counts();
            if self.active_view == crate::state::ActiveView::Board {
                self.ensure_active_board_cache();
            }
            self.show_next_pending_notice();
            return;
        };
        let attempt = self.lock.entry.text.clone();
        self.lock.error = None;
        self.spawn_lock_job(move || match check_password(&hash, &attempt) {
            PasswordCheck::Match => LockJobResult::Unlock(true),
            PasswordCheck::Wrong => LockJobResult::Unlock(false),
            PasswordCheck::Unusable => LockJobResult::Unusable,
        });
    }

    /// Validates the Password card's new-password fields and hashes off-thread.
    pub fn submit_set_password(&mut self) {
        if self.lock.busy {
            return;
        }
        if let Some(why) = self.password_changes_blocked() {
            self.lock.setup_error = Some(why);
            return;
        }
        let new = self.lock.new_password.text.clone();
        let confirm = self.lock.confirm_password.text.clone();
        if new.chars().count() < MIN_PASSWORD_LEN {
            self.lock.setup_error = Some(format!("Use at least {MIN_PASSWORD_LEN} characters"));
            return;
        }
        if new != confirm {
            self.lock.setup_error = Some("The two passwords don't match".to_string());
            return;
        }
        self.lock.setup_error = None;
        let params = self.lock.params();
        // Changing an existing password needs the current one first. Verifying is argon2 (slow
        // on purpose), so it runs in the same worker job as the new hash, never on the UI thread.
        let existing = self
            .prefs
            .lock
            .password_hash
            .clone()
            .map(|hash| (hash, self.lock.current_password.text.clone()));
        self.spawn_lock_job(move || {
            if let Some((hash, current)) = existing
                && !verify_password(&hash, &current)
            {
                return LockJobResult::CurrentChecked {
                    ok: false,
                    then: AfterCheck::Change,
                };
            }
            LockJobResult::NewHash(hash_password(&new, params))
        });
    }

    /// Removes the password after verifying the current one.
    pub fn submit_remove_password(&mut self) {
        if self.lock.busy {
            return;
        }
        if let Some(why) = self.password_changes_blocked() {
            self.lock.setup_error = Some(why);
            return;
        }
        let Some(hash) = self.prefs.lock.password_hash.clone() else {
            return;
        };
        let current = self.lock.current_password.text.clone();
        self.lock.setup_error = None;
        self.spawn_lock_job(move || LockJobResult::CurrentChecked {
            ok: verify_password(&hash, &current),
            then: AfterCheck::Remove,
        });
    }

    /// Applies a finished lock job on the UI thread. `true` when something changed.
    pub fn drain_lock_job(&mut self) -> bool {
        let result = self.lock.job.lock().ok().and_then(|mut slot| slot.take());
        let Some(result) = result else {
            return false;
        };
        self.lock.busy = false;
        match result {
            LockJobResult::Unlock(true) => {
                self.lock.locked = false;
                self.lock.entry = TextEdit::default();
                self.lock.error = None;
                self.flush_auto_filing_after_unlock();
                self.refresh_board_visible_counts();
                if self.active_view == crate::state::ActiveView::Board {
                    self.ensure_active_board_cache();
                } else if self.active_view == crate::state::ActiveView::Duplicates {
                    self.reload_duplicates();
                }
                // Launch or background notices (unreadable settings, update alerts) waited for this.
                self.show_next_pending_notice();
            }
            LockJobResult::Unusable => {
                self.lock.entry = TextEdit::default();
                self.lock.error = Some(UNUSABLE_HASH_MESSAGE.to_string());
                self.lock.setup_error = Some(UNUSABLE_HASH_MESSAGE.to_string());
            }
            LockJobResult::Failed => {
                self.lock.entry = TextEdit::default();
                self.lock.error =
                    Some("The password check failed unexpectedly. Try again.".to_string());
                self.lock.setup_error = self.lock.error.clone();
            }
            LockJobResult::Unlock(false) => {
                self.lock.entry = TextEdit::default();
                self.lock.error = Some("Wrong password".to_string());
            }
            LockJobResult::NewHash(Ok(hash)) => {
                let previous = self.prefs.lock.clone();
                self.prefs.lock.password_hash = Some(hash);
                // A lock that failed to load blocked saves; the user chose a new one on purpose.
                if let Some(path) = self.lock_settings_path() {
                    crate::prefs_lenient::unblock_saves_after_new_password(&path);
                }
                if !self.save_prefs_checked() {
                    // Nothing was stored: never claim it was, and never run on a password the
                    // next launch would not know.
                    self.prefs.lock = previous;
                    self.lock.setup_error = Some(
                        "The password could not be saved (the settings file is not writable), \
                         so nothing was changed."
                            .to_string(),
                    );
                    return true;
                }
                self.lock.new_password = TextEdit::default();
                self.lock.confirm_password = TextEdit::default();
                self.lock.current_password = TextEdit::default();
                self.lock.setup_error = None;
                self.status_toast_filter = None;
                self.status_toast = Some("Password saved".to_string());
            }
            LockJobResult::NewHash(Err(e)) => {
                self.lock.setup_error = Some(format!("Could not save the password: {e}"));
            }
            LockJobResult::CurrentChecked {
                ok: true,
                then: AfterCheck::Remove,
            } => {
                let previous = std::mem::take(&mut self.prefs.lock);
                if !self.save_prefs_checked() {
                    self.prefs.lock = previous;
                    self.lock.setup_error = Some(
                        "The password could not be removed (the settings file is not writable), \
                         so it is still on."
                            .to_string(),
                    );
                    return true;
                }
                self.lock.current_password = TextEdit::default();
                self.lock.setup_error = None;
                self.status_toast_filter = None;
                self.status_toast = Some("Password removed".to_string());
            }
            LockJobResult::CurrentChecked {
                ok: true,
                then: AfterCheck::Change,
            } => {}
            LockJobResult::CurrentChecked { ok: false, .. } => {
                self.lock.setup_error = Some("The current password is wrong".to_string());
            }
        }
        true
    }

    pub fn toggle_lock_on_hide(&mut self) {
        self.prefs.lock.lock_on_hide = !self.prefs.lock.lock_on_hide;
        self.save_prefs();
    }
}

/// While locked: Enter submits, nothing else reaches the app. Returns `true` (handled) for
/// every key except plain text editing, which the focused field takes itself.
pub fn locked_key(state: &mut DesktopState, event: &KeyEvent) -> bool {
    if matches!(&event.key, Key::Enter) {
        state.submit_unlock();
        return true;
    }
    // Let the unlock field type, delete and move the caret; swallow every chord.
    let plain_edit = !(event.mods.cmd || event.mods.ctrl || event.mods.alt);
    !plain_edit
}

/// The lock screen: replaces the whole window while locked.
pub fn lock_screen_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    _cx: &mut Cx<DesktopState>,
) -> El {
    let busy = state.lock.busy;
    let card = col()
        .key("lock-card")
        .w(360.0)
        .padding(24.0)
        .gap(14.0)
        .items_center()
        .radius(crate::theme::RADIUS_MODAL)
        .continuous_corners()
        .fill(theme.surface)
        .border_gradient(1.0, theme.border_strong, theme.border)
        .shadow(
            16.0,
            48.0,
            rgba(0, 0, 0, if theme.dark { 0.55 } else { 0.18 }),
        )
        .child(
            el().size(44.0, 44.0)
                .radius(ui::RADIUS_PANEL)
                .center()
                .fill(theme.accent.alpha(0.16))
                .child(icon(&assets::LOCK, 22.0).color(theme.accent)),
        )
        .child(
            col()
                .items_center()
                .gap(3.0)
                .child(
                    text("Suzaku is locked")
                        .font(TYPE_TITLE)
                        .color(theme.text_primary),
                )
                .child(
                    text("Enter your password to continue.")
                        .font(ui::TYPE_HINT)
                        .color(theme.text_tertiary),
                ),
        )
        .child(
            row()
                .key("lock-field-box")
                .w_full()
                .h(36.0)
                .px(11.0)
                .center_y()
                .radius(ui::RADIUS_CONTROL)
                .fill(theme.ctl)
                .border(
                    1.0,
                    if state.lock.error.is_some() {
                        theme.destructive
                    } else {
                        theme.border
                    },
                )
                .child(
                    text_input(&state.lock.entry, TYPE_BODY_MEDIUM)
                        .key("lock-password-input")
                        .autofocus()
                        .label("Password")
                        .single_line()
                        .secure()
                        .h(28.0)
                        .align_y(Align::Center)
                        .grow(1.0)
                        .min_w(0.0)
                        .fill(Color::TRANSPARENT)
                        .focusable(true)
                        .placeholder("Password", theme.text_tertiary)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .on_edit(|s: &mut DesktopState| &mut s.lock.entry),
                ),
        )
        .children(state.lock.error.clone().map(|e| {
            text(e)
                .key("lock-error")
                .w_full()
                .wrap_anywhere()
                .role("alert")
                .font(TYPE_MICRO)
                .color(theme.destructive)
        }))
        .child(
            row()
                .key("lock-unlock")
                .w_full()
                .h(34.0)
                .center()
                .radius(ui::RADIUS_CONTROL)
                .continuous_corners()
                .role("button")
                .label("Unlock")
                .focusable(true)
                .press_scale(0.97)
                .fill(if busy {
                    theme.ctl_strong
                } else {
                    theme.accent_fill
                })
                .on_press(|s: &mut DesktopState| s.submit_unlock())
                .child(
                    text(if busy { "Checking…" } else { "Unlock" })
                        .font(TYPE_SUBHEAD)
                        .color(if busy {
                            theme.text_primary
                        } else {
                            theme.on_accent
                        }),
                ),
        );
    col()
        .key("lock-screen")
        .w_full()
        .h_full()
        .center()
        .fill(theme.bg)
        // The window's own controls sit over the top; empty space still drags the window.
        .window_drag()
        .child(card)
}

// ── Per-folder Eagle password locks ────────────────────────────────────────────────────────

impl DesktopState {
    /// Active unlocked folder IDs whose stored verifier fingerprint still matches the folder's
    /// current password verifier. Fails closed whenever a folder's password was rotated, changed,
    /// or cleared.
    pub fn valid_unlocked_folders(&self) -> std::collections::HashSet<phoenix_core::FolderId> {
        if self.unlocked_folders.is_empty() {
            return std::collections::HashSet::new();
        }
        self.with_folder_index(|index| {
            phoenix_core::folder_lock::valid_unlocked_folders(
                &self.unlocked_folders,
                &index.verifier_fingerprints,
            )
        })
    }

    /// Whether `folder_id` itself currently holds a valid (non-stale) unlock grant.
    pub fn is_folder_directly_unlocked(&self, folder_id: phoenix_core::FolderId) -> bool {
        let Some(&grant_fp) = self.unlocked_folders.get(&folder_id) else {
            return false;
        };
        self.with_folder_index(|index| {
            index.verifier_fingerprints.get(&folder_id) == Some(&grant_fp)
        })
    }

    /// Whether at least one password-protected folder currently holds a valid (non-stale) unlock
    /// grant in this session.
    pub fn has_valid_unlocked_folders(&self) -> bool {
        if self.unlocked_folders.is_empty() {
            return false;
        }
        self.with_folder_index(|index| {
            self.unlocked_folders
                .iter()
                .any(|(fid, fp)| index.verifier_fingerprints.get(fid) == Some(fp))
        })
    }

    /// Immediately revokes any folder unlock grant whose bound verifier fingerprint no longer
    /// matches the current folder tree (password rotated, changed, cleared, or folder deleted).
    ///
    /// When any revoked folder is still password-protected (i.e. its password was rotated), also
    /// clears viewer, selection, inspector, and hover/preview state so no locked metadata or
    /// pixels linger on screen. Returns `true` if any stale grant was removed.
    pub fn prune_stale_folder_unlocks(&mut self) -> bool {
        if self.unlocked_folders.is_empty() {
            return false;
        }
        let (stale, rotated_locked): (Vec<phoenix_core::FolderId>, bool) =
            self.with_folder_index(|index| {
                let mut stale = Vec::new();
                let mut rotated = false;
                for (&fid, &grant_fp) in &self.unlocked_folders {
                    match index.verifier_fingerprints.get(&fid) {
                        Some(&cur_fp) if cur_fp == grant_fp => {}
                        Some(_) => {
                            stale.push(fid);
                            rotated = true;
                        }
                        None => {
                            stale.push(fid);
                        }
                    }
                }
                (stale, rotated)
            });
        if stale.is_empty() {
            return false;
        }
        for fid in stale {
            self.unlocked_folders.remove(&fid);
        }
        self.lock_epoch = self.lock_epoch.wrapping_add(1);
        self.smart_counts_key = None;
        if let Some(lib) = &self.live_library {
            let valid = self.valid_unlocked_folders();
            lib.set_exif_unlocked_folders(&valid);
        }
        self.refresh_siglip2_counts_async();
        self.clear_tag_recursive_counts();
        self.refresh_counts();
        if rotated_locked {
            self.clear_locked_folder_ui_state();
        }
        true
    }

    /// Outermost ancestor (or `folder_id` itself) carrying an active Eagle password lock
    /// that has not been unlocked during this session. O(1) via [`FolderIndex`].
    pub fn blocking_locked_folder(
        &self,
        folder_id: phoenix_core::FolderId,
    ) -> Option<phoenix_core::FolderId> {
        self.with_folder_index(|index| {
            let unlocked = phoenix_core::folder_lock::valid_unlocked_folders(
                &self.unlocked_folders,
                &index.verifier_fingerprints,
            );
            phoenix_core::folder_lock::blocking_locked_folder(
                &index.protected_ancestors,
                folder_id,
                &unlocked,
            )
        })
    }

    /// Whether `folder_id` (or one of its ancestors) is currently password-locked.
    pub fn is_folder_locked(&self, folder_id: phoenix_core::FolderId) -> bool {
        self.blocking_locked_folder(folder_id).is_some()
    }

    /// Whether `folder_id` is password-protected (directly or via an ancestor) AND currently
    /// unlocked (every protected folder in its chain has a valid unlock grant), so a Lock Folder
    /// control should be offered for it.
    pub fn can_relock_folder(&self, folder_id: phoenix_core::FolderId) -> bool {
        self.with_folder_index(|index| {
            let unlocked = phoenix_core::folder_lock::valid_unlocked_folders(
                &self.unlocked_folders,
                &index.verifier_fingerprints,
            );
            phoenix_core::folder_lock::is_folder_unlocked_protected(
                &index.protected_ancestors,
                folder_id,
                &unlocked,
            )
        })
    }

    /// Directly-protected folder IDs in `folder_id`'s chain (itself if protected, protected
    /// ancestors up to the root, and nested protected descendants under those locked folders)
    /// that should be re-locked together.
    pub fn chain_relock_targets(
        &self,
        folder_id: phoenix_core::FolderId,
    ) -> Vec<phoenix_core::FolderId> {
        self.with_folder_index(|index| {
            phoenix_core::folder_lock::chain_relock_targets(
                &index.protected_ancestors,
                &index.direct_protected,
                folder_id,
            )
        })
    }

    /// Whether `folder_id` (or any ancestor) is password-protected, ignoring desktop's interactive
    /// `unlocked_folders` session state. Used for MCP-strict enforcement.
    pub fn is_folder_password_protected(&self, folder_id: phoenix_core::FolderId) -> bool {
        self.with_folder_index(|index| index.protected_ancestors.contains_key(&folder_id))
    }

    /// True if any folder in the library carries an Eagle password lock.
    pub fn any_protected_folders(&self) -> bool {
        self.with_folder_index(|index| !index.protected_ancestors.is_empty())
    }

    /// Set of every password-protected folder and descendant, ignoring `unlocked_folders`.
    pub fn all_protected_folder_ids(&self) -> std::collections::HashSet<phoenix_core::FolderId> {
        self.with_folder_index(|index| index.protected_ancestors.keys().copied().collect())
    }

    /// Returns the subset of `item_ids` that belong to any password-protected folder (or
    /// descendant), ignoring desktop's interactive `unlocked_folders` session state. Fails closed
    /// on storage errors or when viewing a protected folder without a backing database.
    pub fn mcp_locked_item_ids(
        &self,
        item_ids: &[phoenix_core::ItemId],
    ) -> std::collections::HashSet<phoenix_core::ItemId> {
        if item_ids.is_empty() || !self.any_protected_folders() {
            return std::collections::HashSet::new();
        }
        let protected = self.all_protected_folder_ids();
        if let Some(ref lib) = self.live_library {
            return match lib.locked_item_ids_among(item_ids, &protected) {
                Ok(locked) => locked,
                Err(_) => item_ids.iter().copied().collect(),
            };
        }
        let mut locked = std::collections::HashSet::new();
        if self
            .active_folder
            .is_some_and(|fid| protected.contains(&fid))
        {
            locked.extend(item_ids.iter().copied());
            return locked;
        }
        for &id in item_ids {
            if let Some(ref detail) = self.selected_item_detail
                && detail.id == id
            {
                if detail.folders.iter().any(|fid| protected.contains(fid)) {
                    locked.insert(id);
                }
            } else if let Some(summary) = self.store.get_by_id(id) {
                if summary.folders.iter().any(|fid| protected.contains(fid)) {
                    locked.insert(id);
                }
            } else {
                // Without a backing database or hydrated summary we cannot prove the item sits
                // outside every protected folder: fail closed.
                locked.insert(id);
            }
        }
        locked
    }

    /// Sorted ids of every currently locked Eagle folder (and its locked descendants).
    pub fn locked_folder_ids_set(&self) -> Vec<phoenix_core::FolderId> {
        self.with_folder_index(|index| {
            if index.direct_protected.is_empty() {
                return Vec::new();
            }
            let unlocked = phoenix_core::folder_lock::valid_unlocked_folders(
                &self.unlocked_folders,
                &index.verifier_fingerprints,
            );
            if index
                .direct_protected
                .iter()
                .all(|fid| unlocked.contains(fid))
            {
                return Vec::new();
            }
            phoenix_core::folder_lock::locked_folder_ids(&index.protected_ancestors, &unlocked)
        })
    }

    /// Verifies `candidate` against an Eagle `password` verifier (Argon2id PHC, SHA-256 hex, or
    /// plaintext), delegating to the canonical `phoenix_core::folder_lock` policy.
    pub fn verify_folder_password_value(verifier: &str, candidate: &str) -> bool {
        phoenix_core::folder_lock::verify_folder_password(verifier, candidate)
    }

    fn apply_folder_unlock_outcome(
        &mut self,
        target: phoenix_core::FolderId,
        verifier_fp: phoenix_core::folder_lock::VerifierFingerprint,
        matched: bool,
    ) -> bool {
        // Verify that the folder's current password verifier still matches the one checked off
        // the UI thread (fail closed if rotated mid-verification).
        let current_fp = self
            .folder(target)
            .and_then(|f| f.password_verifier())
            .map(|v| phoenix_core::folder_lock::VerifierFingerprint::from_verifier(&v));
        if !matched || current_fp != Some(verifier_fp) {
            if self
                .active_folder
                .and_then(|active| self.blocking_locked_folder(active))
                == Some(target)
                || self.active_folder.is_none()
            {
                self.folder_unlock_error = Some("Incorrect folder password".to_string());
            }
            return false;
        }
        let Some(name) = self.folder(target).map(|f| f.name.clone()) else {
            return false;
        };
        let active_blocker = self
            .active_folder
            .and_then(|active| self.blocking_locked_folder(active));
        self.unlocked_folders.insert(target, verifier_fp);
        self.lock_epoch = self.lock_epoch.wrapping_add(1);
        self.smart_counts_key = None;
        self.covers_generation.fetch_add(1, Ordering::AcqRel);
        self.covers_pending.clear();
        self.covers_empty.clear();
        if active_blocker == Some(target) || self.active_folder.is_none() {
            self.reset_folder_unlock_prompt();
        }
        self.touch_folder_tree();
        self.refresh_counts();
        self.refresh_live_query();
        self.refresh_siglip2_counts_async();
        if self.active_view == crate::state::ActiveView::Duplicates && !self.lock.locked {
            self.reload_duplicates();
        }
        self.status_toast = Some(format!("Unlocked “{name}”"));
        true
    }

    /// Attempts to unlock `folder_id` (or its blocking locked ancestor) synchronously.
    pub fn try_unlock_folder(
        &mut self,
        folder_id: phoenix_core::FolderId,
        candidate: &str,
    ) -> bool {
        let target = self.blocking_locked_folder(folder_id).unwrap_or(folder_id);
        let Some(verifier) = self.folder(target).and_then(|f| f.password_verifier()) else {
            return false;
        };
        let verifier_fp = phoenix_core::folder_lock::VerifierFingerprint::from_verifier(&verifier);
        let matched = Self::verify_folder_password_value(&verifier, candidate);
        self.apply_folder_unlock_outcome(target, verifier_fp, matched)
    }

    /// Submits a folder password check off the UI thread so Argon2id verifiers never stall frames;
    /// [`Self::drain_folder_unlock_job`] applies the result on the UI poll loop.
    pub fn submit_folder_unlock(&mut self, folder_id: phoenix_core::FolderId) {
        if self.folder_unlock_busy {
            return;
        }
        let target = self.blocking_locked_folder(folder_id).unwrap_or(folder_id);
        let Some(verifier) = self.folder(target).and_then(|f| f.password_verifier()) else {
            return;
        };
        let verifier_fp = phoenix_core::folder_lock::VerifierFingerprint::from_verifier(&verifier);
        let attempt = self.folder_unlock_edit.text.clone();
        if attempt.is_empty() {
            self.folder_unlock_error = Some("Enter the folder password".to_string());
            return;
        }
        self.folder_unlock_error = None;
        self.folder_unlock_busy = true;
        let slot = Arc::clone(&self.folder_unlock_job);
        let waker = self.waker.clone();
        let spawned = std::thread::Builder::new()
            .name("suzaku-folder-lock".into())
            .spawn(move || {
                let matched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Self::verify_folder_password_value(&verifier, &attempt)
                }))
                .unwrap_or(false);
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some((target, verifier_fp, matched));
                }
                if let Some(waker) = waker {
                    waker();
                }
            });
        if spawned.is_err() {
            self.folder_unlock_busy = false;
            self.folder_unlock_error =
                Some("Could not start the folder password check".to_string());
        }
    }

    /// Applies a finished off-thread folder password check on the UI thread.
    pub fn drain_folder_unlock_job(&mut self) -> bool {
        let result = self
            .folder_unlock_job
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        let Some((target, verifier_fp, matched)) = result else {
            return false;
        };
        self.folder_unlock_busy = false;
        self.apply_folder_unlock_outcome(target, verifier_fp, matched);
        true
    }

    /// Clears viewer, selection, inspector, compare, duplicate finder, moodboard cache, and
    /// hover/preview state so no locked metadata or pixels linger on screen after a folder relock
    /// or password rotation.
    fn clear_locked_folder_ui_state(&mut self) {
        self.cancel_semantic_search();
        crate::grid::cancel_copy_image(self);
        self.cancel_active_board_drag();
        self.cancel_board_crop();
        self.board.clear_selection();
        self.board.close_popovers();
        self.clear_selection();
        self.detail_generation.fetch_add(1, Ordering::SeqCst);
        self.selected_item_detail = None;
        self.inspector_extra = None;
        self.duplicate_groups.clear();
        self.duplicates_unhashed = 0;
        self.duplicates_loading = false;
        self.duplicates_generation = self.duplicates_generation.wrapping_add(1);
        self.covers_generation.fetch_add(1, Ordering::AcqRel);
        self.covers_pending.clear();
        self.covers_empty.clear();
        for meta in self.folder_meta.values_mut() {
            meta.cover_path = None;
        }
        self.viewer_path_generation.fetch_add(1, Ordering::AcqRel);
        for pending in &self.viewer_path_requests {
            pending.set(None);
        }
        self.invalidate_multi_meta();
        self.inspector_editing_name = false;
        self.inspector_name_input.clear();
        self.inspector_name_edit = TextEdit::default();
        self.inspector_note_input.clear();
        self.inspector_note_edit = TextEdit::default();
        self.inspector_url_input.clear();
        self.inspector_url_edit = TextEdit::default();
        self.inspector_tag_input.clear();
        self.inspector_tag_edit = TextEdit::default();
        self.tag_popup = crate::tag_suggest::TagFieldPopup::default();
        if self
            .folder_description_target
            .is_some_and(|fid| self.is_folder_locked(fid))
        {
            self.folder_description_target = None;
            self.folder_description_edit = TextEdit::default();
        }
        self.crumb_popover_open = false;
        if matches!(
            self.dialog,
            Some(
                crate::dialogs::Dialog::RenameFolder(_)
                    | crate::dialogs::Dialog::DeleteFolder(_)
                    | crate::dialogs::Dialog::MoveFolder(_)
                    | crate::dialogs::Dialog::MoveItems(_)
                    | crate::dialogs::Dialog::BatchRename
                    | crate::dialogs::Dialog::QuickMove
                    | crate::dialogs::Dialog::AddTag
                    | crate::dialogs::Dialog::Export
                    | crate::dialogs::Dialog::Originals
                    | crate::dialogs::Dialog::CreateBoard
                    | crate::dialogs::Dialog::RenameBoard
                    | crate::dialogs::Dialog::DeleteBoard
                    | crate::dialogs::Dialog::EditBoardNote
            )
        ) {
            self.close_dialog();
        }
        self.active_subfolders.clear();
        self.invalidate_board_item_cache();
        self.hovered_set = None;
        self.hovered_island_star = None;
        self.hovered_rating_star = None;
        self.island_tag_popover_open = false;
        self.pending_random_image = None;
        if let Some(hovered_id) = self.scrub.hovered() {
            self.scrub.leave(hovered_id);
        }
        self.scrub.viewer_close();
        self.folder_scrub.clear_all();
        self.viewer_open = false;
        self.viewer_pane_open = false;
        self.viewer_fullscreen = false;
        self.viewer_slideshow = false;
        self.viewer_slideshow_menu_open = false;
        self.viewer_compare_item = None;
        self.viewer_loupe_active = false;
        self.viewer_loupe_hovering = false;
        self.viewer_video_hovering = false;
        self.viewer_tap = Default::default();
        self.viewer_edit.crop = None;
        self.viewer_edit.eyedropper = false;
        self.viewer_edit.picked = None;
        self.viewer_edit.menu = None;
        self.viewer_edit.pending_crop = None;
        self.viewer_edit.pending_crop_since = None;
        crate::viewer::edit::clear_grayscale_cache();
        crate::bookmark_preview::clear_cache();
        crate::funscript::ui::clear_standalone_preview_cache();
        crate::funscript::automatch::clear_cached_state();
        self.comments = Default::default();
        self.filmstrip_revealed = None;
        self.detached_filmstrip_revealed = None;
        self.viewer_paths.borrow_mut().clear();
        self.popup = None;
        self.detached_popup = None;
        self.cancel_originals();
        self.export_cancel.store(true, Ordering::Release);
        self.cancel_board_export();
        self.toast_reveal_path = None;
        if self.viewer_detached {
            crate::viewer::close_detached_viewer(self);
        }
        crate::viewer::stop_video_player();
        crate::inspector::stop_inspector_video_player();
        crate::viewer::clear_font_preview_cache();
        self.viewer_font_sample_edit = rune::TextEdit::default();
        self.reset_viewer_model3d_state();
        self.reset_folder_unlock_prompt();
    }

    /// Shared cleanup after locking folders (both [`Self::engage_lock`] and
    /// [`Self::lock_folder_again`]): updates the lock epoch and EXIF unlocked set, clears locked
    /// UI/selection/inspector/duplicate/cover state, bumps `detail_generation`, invalidates Smart
    /// Folder counts, refreshes sidebar & tag counts, touches the folder tree, and refreshes the
    /// live query so no re-locked vault items survive on screen.
    fn finish_folder_relock(&mut self) {
        self.lock_epoch = self.lock_epoch.wrapping_add(1);
        self.smart_counts_key = None;
        self.smart_folder_counts.clear();
        if let Some(lib) = &self.live_library {
            let valid = self.valid_unlocked_folders();
            lib.set_exif_unlocked_folders(&valid);
        }
        self.refresh_siglip2_counts_async();
        self.clear_locked_folder_ui_state();
        self.clear_tag_recursive_counts();
        self.touch_folder_tree();
        self.refresh_counts();
        self.refresh_live_query();
        self.refresh_siglip2_counts_async();
        if self.active_view == crate::state::ActiveView::Duplicates && !self.lock.locked {
            self.reload_duplicates();
        }
        if self.lock.locked {
            self.clear_selection();
            self.selected_item_detail = None;
            self.inspector_extra = None;
        }
    }

    /// Re-locks `folder_id` and its full protected chain (itself if protected, any unlocked
    /// protected ancestors up to the root, and any unlocked nested protected descendants under
    /// those locked folders), immediately clearing viewer, selection, inspector, compare, and
    /// hover/preview state so no locked metadata or pixels linger on screen.
    pub fn lock_folder_again(&mut self, folder_id: phoenix_core::FolderId) {
        let targets = self.chain_relock_targets(folder_id);
        let mut removed_any = false;
        for tid in &targets {
            if self.unlocked_folders.remove(tid).is_some() {
                removed_any = true;
            }
        }
        if !removed_any {
            return;
        }
        let label_target = self
            .with_folder_index(|index| {
                index
                    .protected_ancestors
                    .get(&folder_id)
                    .and_then(|chain| chain.first().copied())
            })
            .unwrap_or(folder_id);
        let name = self
            .folder(label_target)
            .map(|f| f.name.clone())
            .unwrap_or_else(|| format!("Folder {}", label_target.0));
        self.finish_folder_relock();
        self.status_toast_filter = None;
        self.status_toast = Some(format!("Locked “{name}”"));
    }
}

/// Centered unlock prompt displayed in place of a password-protected Eagle folder's contents.
pub fn locked_folder_prompt(
    state: &DesktopState,
    lock_fid: phoenix_core::FolderId,
    theme: &PhoenixTheme,
) -> El {
    let (name, hint) = state
        .folder(lock_fid)
        .map(|f| (f.name.clone(), f.password_tips()))
        .unwrap_or_else(|| (format!("Folder {}", lock_fid.0), None));
    let busy = state.folder_unlock_busy;

    let mut card = col()
        .key("folder-lock-card")
        .w(340.0)
        .padding(22.0)
        .gap(12.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .fill(theme.sidebar)
        .border(1.0, theme.border)
        .child(
            row()
                .key("folder-lock-head")
                .w_full()
                .gap(8.0)
                .center_y()
                .child(icon(&assets::LOCK, 18.0).color(theme.accent))
                .child(
                    text(format!("“{name}” is locked"))
                        .key("folder-lock-title")
                        .font(TYPE_TITLE)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                ),
        )
        .child(
            text("Enter this Eagle folder's password to view its contents for this session.")
                .key("folder-lock-desc")
                .font(TYPE_MICRO)
                .color(theme.text_secondary)
                .w_full()
                .wrap(),
        );

    if let Some(tips) = hint {
        card = card.child(
            text(format!("Hint: {tips}"))
                .key("folder-lock-hint")
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        );
    }

    let button_label = if busy { "Checking…" } else { "Unlock Folder" };
    card = card
        .child(
            row()
                .key("folder-lock-input-wrap")
                .w_full()
                .h(32.0)
                .px(10.0)
                .center_y()
                .radius(ui::RADIUS_CONTROL)
                .fill(theme.surface)
                .border(1.0, theme.border)
                .child(
                    text_input(&state.folder_unlock_edit, TYPE_BODY_MEDIUM)
                        .key("folder-lock-input")
                        .autofocus()
                        .label("Folder password")
                        .single_line()
                        .secure()
                        .h(26.0)
                        .align_y(Align::Center)
                        .grow(1.0)
                        .min_w(0.0)
                        .fill(Color::TRANSPARENT)
                        .focusable(!busy)
                        .placeholder("Folder password", theme.text_tertiary)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .on_edit(|s: &mut DesktopState| &mut s.folder_unlock_edit)
                        .on_input_change(|s: &mut DesktopState, _tx| {
                            s.folder_unlock_input.clone_from(&s.folder_unlock_edit.text);
                            s.folder_unlock_error = None;
                        })
                        .on_submit(move |s: &mut DesktopState, _tx| {
                            s.submit_folder_unlock(lock_fid);
                        }),
                ),
        )
        .children(state.folder_unlock_error.clone().map(|err| {
            text(err)
                .key("folder-lock-error")
                .w_full()
                .role("alert")
                .font(TYPE_MICRO)
                .color(theme.destructive)
        }))
        .child(
            row()
                .key("folder-lock-submit")
                .w_full()
                .h(32.0)
                .center()
                .radius(ui::RADIUS_CONTROL)
                .continuous_corners()
                .role("button")
                .label(button_label)
                .focusable(!busy)
                .press_scale(if busy { 1.0 } else { 0.97 })
                .fill(if busy {
                    theme.surface
                } else {
                    theme.accent_fill
                })
                .on_press(move |s: &mut DesktopState| {
                    s.submit_folder_unlock(lock_fid);
                })
                .child(text(button_label).font(TYPE_SUBHEAD).color(if busy {
                    theme.text_secondary
                } else {
                    theme.on_accent
                })),
        );

    col()
        .key("folder-lock-view")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .center()
        .child(card)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fast(state: &mut DesktopState) {
        state.lock.params_override = Some((8, 1));
    }

    fn wait(state: &mut DesktopState) {
        for _ in 0..400 {
            if state.drain_lock_job() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("lock job never finished");
    }

    #[test]
    fn hashes_are_salted_argon2id_and_verify() {
        let p = Params::new(8, 1, 1, None).unwrap();
        let a = hash_password("hunter22", p.clone()).unwrap();
        let b = hash_password("hunter22", p).unwrap();
        assert!(a.starts_with("$argon2id$"));
        assert_ne!(a, b, "each hash gets its own salt");
        assert!(!a.contains("hunter22"));
        assert!(verify_password(&a, "hunter22"));
        assert!(!verify_password(&a, "hunter23"));
        assert!(!verify_password("not a hash", "hunter22"));
    }

    #[test]
    fn setting_locking_and_unlocking_round_trip() {
        let mut s = DesktopState::default();
        fast(&mut s);
        s.lock.new_password = TextEdit::new("abc");
        s.lock.confirm_password = TextEdit::new("abc");
        s.submit_set_password();
        assert!(s.lock.setup_error.as_deref().unwrap().contains("at least"));
        s.lock.new_password = TextEdit::new("secret1");
        s.lock.confirm_password = TextEdit::new("secret2");
        s.submit_set_password();
        assert!(s.lock.setup_error.as_deref().unwrap().contains("match"));
        s.lock.confirm_password = TextEdit::new("secret1");
        s.submit_set_password();
        wait(&mut s);
        let stored = s.prefs.lock.password_hash.clone().expect("hash saved");
        assert!(stored.starts_with("$argon2id$") && !stored.contains("secret1"));

        s.lock_now();
        assert!(s.is_locked());
        s.lock.entry = TextEdit::new("wrong");
        s.submit_unlock();
        wait(&mut s);
        assert!(s.is_locked());
        assert_eq!(s.lock.error.as_deref(), Some("Wrong password"));
        s.lock.entry = TextEdit::new("secret1");
        s.submit_unlock();
        wait(&mut s);
        assert!(!s.is_locked());
    }

    #[test]
    fn lock_now_without_a_password_opens_the_password_section() {
        let mut s = DesktopState::default();
        s.lock_now();
        assert!(!s.is_locked());
        assert!(s.settings_open);
        assert_eq!(s.settings_tab, SettingsTab::Password);
    }

    #[test]
    fn changing_or_removing_needs_the_current_password() {
        let mut s = DesktopState::default();
        fast(&mut s);
        s.prefs.lock.password_hash =
            Some(hash_password("old-pass", Params::new(8, 1, 1, None).unwrap()).unwrap());
        s.lock.new_password = TextEdit::new("new-pass");
        s.lock.confirm_password = TextEdit::new("new-pass");
        s.lock.current_password = TextEdit::new("nope");
        s.submit_set_password();
        wait(&mut s);
        assert!(s.lock.setup_error.as_deref().unwrap().contains("current"));
        s.submit_remove_password();
        wait(&mut s);
        assert!(s.has_password(), "wrong current password keeps the lock");
        s.lock.current_password = TextEdit::new("old-pass");
        s.submit_remove_password();
        wait(&mut s);
        assert!(!s.has_password());
    }

    #[test]
    fn locking_closes_overlays_and_stops_the_viewer() {
        let mut s = DesktopState::default();
        s.prefs.lock.password_hash =
            Some(hash_password("pw-1234", Params::new(8, 1, 1, None).unwrap()).unwrap());
        s.settings_open = true;
        s.viewer_open = true;
        s.command_palette_open = true;
        s.status_toast = Some("secret path".to_string());
        s.lock_at_launch();
        assert!(s.is_locked());
        assert!(!s.settings_open && !s.viewer_open && !s.command_palette_open);
        assert!(s.status_toast.is_none());
    }

    fn with_password(s: &mut DesktopState) {
        s.prefs.lock.password_hash =
            Some(hash_password("pw-1234", Params::new(8, 1, 1, None).unwrap()).unwrap());
    }

    #[test]
    fn locking_clears_shortcut_captures_and_closes_every_overlay() {
        let mut s = DesktopState::default();
        with_password(&mut s);
        s.capturing_shortcut = Some(crate::state::ShortcutAction::OpenViewer);
        crate::actions_ui::open_new_editor(&mut s);
        s.actions.open = true;
        s.actions.editor.as_mut().unwrap().capturing_shortcut = true;
        s.actions.editor.as_mut().unwrap().name_edit = TextEdit::new("my unsaved draft");
        s.quick_switcher.open = true;
        s.app_menu.open = true;
        s.engage_lock_for_tests();
        assert!(s.capturing_shortcut.is_none());
        let draft = s
            .actions
            .editor
            .as_ref()
            .expect("the draft survives the lock");
        assert_eq!(draft.name_edit.text, "my unsaved draft");
        assert!(
            !draft.capturing_shortcut,
            "the Actions editor's capture must not swallow the first password characters"
        );
        assert!(s.open_overlays().is_empty());
        assert!(!s.actions.open, "the panel itself is hidden");
        // Still locked: it stays hidden. Unlocked: it comes back with the draft.
        assert!(!s.resume_actions_if_idle());
        s.lock.locked = false;
        assert!(s.resume_actions_if_idle());
        assert!(s.actions.open);
        assert_eq!(
            s.actions.editor.as_ref().unwrap().name_edit.text,
            "my unsaved draft"
        );
    }

    #[test]
    fn locking_does_not_forget_a_password_job_still_running() {
        let mut s = DesktopState::default();
        with_password(&mut s);
        fast(&mut s);
        s.lock.busy = true; // a change-password hash is being computed
        s.engage_lock_for_tests();
        assert!(
            s.lock.busy,
            "the in-flight job keeps owning the single result slot"
        );
        // The unlock button does nothing until that job has landed, so it cannot overwrite it.
        s.lock.entry = TextEdit::new("pw-1234");
        s.submit_unlock();
        assert!(s.is_locked());
        assert!(s.lock.job.lock().unwrap().is_none());
    }

    #[test]
    fn a_stored_hash_with_a_trivial_or_absurd_cost_is_refused() {
        let cheap = Params::new(8, 1, 1, None).unwrap();
        let hash = hash_password("pw-1234", cheap.clone()).unwrap();
        // Test builds allow the cheap cost (so the suite stays fast); release builds' bounds:
        assert!(verify_password(&hash, "pw-1234"));
        assert!(
            !stored_cost_in_bounds(&cheap, 1024, 2),
            "a trivial cost is refused"
        );
        assert!(
            stored_cost_in_bounds(&production_params(), 1024, 2),
            "what we write passes"
        );
        assert!(!stored_cost_in_bounds(
            &Params::new(19 * 1024, 1, 1, None).unwrap(),
            1024,
            2
        ));
        let too_big = Params::new(MAX_STORED_M_COST_KIB + 8, 1, 1, None).unwrap();
        let hash = hash_password("pw-1234", too_big).unwrap();
        assert!(!verify_password(&hash, "pw-1234"));
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("suzaku-lock-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_password_is_refused_while_the_settings_file_could_not_be_read() {
        let dir = temp_dir("blocked");
        let path = dir.join("desktop_settings.json");
        std::fs::write(&path, "{}").unwrap();
        crate::prefs_lenient::block_saves(&path, false);
        let mut s = DesktopState::default();
        fast(&mut s);
        s.lock.settings_path_override = Some(path.clone());
        s.lock.new_password = TextEdit::new("secret1");
        s.lock.confirm_password = TextEdit::new("secret1");
        s.submit_set_password();
        assert!(!s.lock.busy, "no job: nothing would be stored");
        assert!(
            s.lock
                .setup_error
                .as_deref()
                .unwrap()
                .contains("could not be read"),
            "{:?}",
            s.lock.setup_error
        );
        assert!(s.prefs.lock.password_hash.is_none());
        assert!(s.status_toast.is_none(), "never \"Password saved\"");
        // Fixing the file and retrying reading unblocks it.
        s.retry_settings_read();
        assert!(s.password_changes_blocked().is_none());
        s.submit_set_password();
        wait(&mut s);
        assert!(s.prefs.lock.password_hash.is_some());
        assert_eq!(s.status_toast.as_deref(), Some("Password saved"));
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("$argon2id$"), "stored: {on_disk}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_that_fails_is_not_reported_as_saved() {
        let dir = temp_dir("unwritable");
        // The "settings file" sits under a regular file, so it can never be written.
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, "x").unwrap();
        let mut s = DesktopState::default();
        fast(&mut s);
        s.lock.settings_path_override = Some(blocker.join("desktop_settings.json"));
        s.lock.new_password = TextEdit::new("secret1");
        s.lock.confirm_password = TextEdit::new("secret1");
        s.submit_set_password();
        wait(&mut s);
        assert!(s.prefs.lock.password_hash.is_none(), "rolled back");
        assert!(s.status_toast.is_none());
        assert!(
            s.lock
                .setup_error
                .as_deref()
                .unwrap()
                .contains("could not be saved")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lock_job_that_panics_ends_checking() {
        let mut s = DesktopState::default();
        with_password(&mut s);
        s.engage_lock_for_tests();
        s.spawn_lock_job(|| panic!("worker bug"));
        wait(&mut s);
        assert!(!s.lock.busy, "not stuck on Checking…");
        assert!(
            s.lock
                .error
                .as_deref()
                .unwrap()
                .contains("failed unexpectedly")
        );
        assert!(s.is_locked());
    }

    #[test]
    fn an_unusable_stored_hash_is_a_lost_lock_not_a_wrong_password() {
        let mut s = DesktopState::default();
        s.prefs.lock.password_hash = Some("not a phc string".to_string());
        s.engage_lock_for_tests();
        s.lock.entry = TextEdit::new("whatever");
        s.submit_unlock();
        wait(&mut s);
        let e = s.lock.error.clone().unwrap();
        assert!(
            e.contains("cannot be checked") && e.contains("desktop_settings.json"),
            "{e}"
        );
        assert_ne!(e, "Wrong password");
        let cheap = Params::new(8, 1, 1, None).unwrap();
        let hash = hash_password("pw-1234", cheap).unwrap();
        assert_eq!(check_password(&hash, "pw-1234"), PasswordCheck::Match);
        assert_eq!(check_password(&hash, "nope"), PasswordCheck::Wrong);
    }

    #[test]
    fn a_launch_notice_behind_the_lock_screen_shows_after_the_unlock() {
        let mut s = DesktopState::default();
        fast(&mut s);
        with_password(&mut s);
        s.lock_at_launch();
        s.show_launch_notice("Settings file could not be read".to_string());
        assert!(s.status_toast.is_none());
        s.lock.entry = TextEdit::new("pw-1234");
        s.submit_unlock();
        wait(&mut s);
        assert!(!s.is_locked());
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Settings file could not be read")
        );
    }

    #[test]
    fn multiple_launch_notices_queue_fifo_across_lock_and_dismissal() {
        let mut s = DesktopState::default();
        s.engage_lock_for_tests();
        s.show_launch_notice("Settings file could not be read".to_string());
        s.show_launch_notice("The last update could not be installed.".to_string());
        assert!(s.status_toast.is_none());
        assert_eq!(s.lock.pending_notices.len(), 2);

        s.submit_unlock();
        assert!(!s.is_locked());
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Settings file could not be read")
        );

        s.dismiss_status_toast();
        assert_eq!(
            s.status_toast.as_deref(),
            Some("The last update could not be installed.")
        );

        // Unlocked launch notice while another toast is active also queues instead of clobbering.
        s.show_launch_notice("Suzaku 0.10.0 will install when you quit.".to_string());
        assert_eq!(
            s.status_toast.as_deref(),
            Some("The last update could not be installed.")
        );
        // Auto-dismissing advances to the next queued notice.
        assert!(!s.tick_status_toast(1.0));
        assert!(s.tick_status_toast(60.0));
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Suzaku 0.10.0 will install when you quit.")
        );
    }

    #[test]
    fn sha256_folder_verifier_rejects_raw_digest_as_plaintext_password() {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(b"real-secret");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert!(DesktopState::verify_folder_password_value(
            &hex,
            "real-secret"
        ));
        assert!(!DesktopState::verify_folder_password_value(&hex, &hex));
        assert!(!DesktopState::verify_folder_password_value(
            &hex.to_ascii_uppercase(),
            &hex
        ));
    }

    #[test]
    fn off_thread_folder_unlock_and_navigation_reset_stale_unlock_fields() {
        use phoenix_core::{Folder, FolderId};
        let mut s = DesktopState {
            folders: vec![
                Folder {
                    id: FolderId(10),
                    eagle_id: None,
                    parent_id: None,
                    name: "Locked A".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 2,
                    eagle_extra_json: Some(r#"{"password":"alpha"}"#.into()),
                },
                Folder {
                    id: FolderId(11),
                    eagle_id: None,
                    parent_id: None,
                    name: "Locked B".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 1,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 2,
                    eagle_extra_json: Some(r#"{"password":"beta"}"#.into()),
                },
            ],
            ..DesktopState::default()
        };
        s.touch_folder_tree();
        s.open_folder_generic(FolderId(10));
        s.folder_unlock_edit = TextEdit::new("wrong");
        s.folder_unlock_input = "wrong".into();
        s.submit_folder_unlock(FolderId(10));
        for _ in 0..400 {
            if s.drain_folder_unlock_job() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!s.folder_unlock_busy);
        assert_eq!(
            s.folder_unlock_error.as_deref(),
            Some("Incorrect folder password")
        );

        // Switching to another folder resets both typed text and the error banner.
        s.open_folder_generic(FolderId(11));
        assert!(s.folder_unlock_edit.text.is_empty());
        assert!(s.folder_unlock_input.is_empty());
        assert!(s.folder_unlock_error.is_none());

        s.folder_unlock_edit = TextEdit::new("beta");
        s.submit_folder_unlock(FolderId(11));
        for _ in 0..400 {
            if s.drain_folder_unlock_job() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!s.is_folder_locked(FolderId(11)));
        assert!(s.is_folder_locked(FolderId(10)));
    }

    #[test]
    fn background_unlock_completion_preserves_prompt_when_user_switched_folders() {
        use phoenix_core::{Folder, FolderId};
        let mut s = DesktopState {
            folders: vec![
                Folder {
                    id: FolderId(10),
                    eagle_id: None,
                    parent_id: None,
                    name: "Locked A".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 2,
                    eagle_extra_json: Some(r#"{"password":"alpha"}"#.into()),
                },
                Folder {
                    id: FolderId(11),
                    eagle_id: None,
                    parent_id: None,
                    name: "Locked B".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 1,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 2,
                    eagle_extra_json: Some(r#"{"password":"beta"}"#.into()),
                },
            ],
            ..DesktopState::default()
        };
        s.touch_folder_tree();
        // User navigates to Locked B and starts typing B's password while an earlier background
        // unlock for Locked A finishes.
        s.open_folder_generic(FolderId(11));
        s.folder_unlock_edit = TextEdit::new("beta-partial");
        s.folder_unlock_input = "beta-partial".into();
        if let Ok(mut slot) = s.folder_unlock_job.lock() {
            let fp = phoenix_core::folder_lock::VerifierFingerprint::from_verifier("alpha");
            *slot = Some((FolderId(10), fp, true));
        }
        s.folder_unlock_busy = true;
        assert!(s.drain_folder_unlock_job());
        assert!(!s.is_folder_locked(FolderId(10)));
        assert!(s.is_folder_locked(FolderId(11)));
        assert_eq!(
            s.folder_unlock_edit.text, "beta-partial",
            "background unlock of folder A must not wipe user input for folder B"
        );
    }

    #[test]
    fn lock_folder_again_and_engage_lock_clear_grayscale_cache_and_cancel_inflight() {
        use phoenix_core::{Folder, FolderId};
        let _guard = crate::viewer::edit::global_grayscale_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::viewer::edit::clear_grayscale_cache();

        let mut s = DesktopState {
            folders: vec![Folder {
                id: FolderId(42),
                eagle_id: None,
                parent_id: None,
                name: "Secret".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 1,
                eagle_extra_json: Some(r#"{"password":"secret"}"#.into()),
            }],
            ..DesktopState::default()
        };
        s.touch_folder_tree();
        assert!(s.try_unlock_folder(FolderId(42), "secret"));

        // Populate grayscale cache and enqueue a live background conversion for a private frame.
        let cached_px = rune::Pixels::from_rgba(8, 8, [255, 0, 0, 255].repeat(64));
        let _ = crate::viewer::edit::to_grayscale_pixels(&cached_px);
        assert_eq!(crate::viewer::edit::grayscale_cache_stats().0, 1);

        let inflight_px = rune::Pixels::from_rgba(512, 512, [0, 255, 0, 255].repeat(512 * 512));
        crate::viewer::edit::enqueue_grayscale_async_for_test(&inflight_px);

        // Re-locking the folder must clear all cached grayscale pixels AND cancel in-flight work.
        s.lock_folder_again(FolderId(42));
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert_eq!(
            crate::viewer::edit::grayscale_cache_stats(),
            (0, 0),
            "lock_folder_again must clear GrayscaleLru and cancel in-flight conversions"
        );

        // Engaging full app lock must also clear all cached grayscale pixels.
        let _ = crate::viewer::edit::to_grayscale_pixels(&cached_px);
        assert_eq!(crate::viewer::edit::grayscale_cache_stats().0, 1);
        s.engage_lock_for_tests();
        assert_eq!(
            crate::viewer::edit::grayscale_cache_stats(),
            (0, 0),
            "engage_lock must clear GrayscaleLru"
        );
    }

    #[test]
    fn lock_folder_again_and_engage_lock_clear_bookmark_preview_cache() {
        use phoenix_core::{ContentRating, Folder, FolderId, ItemId, MediaKind};
        use phoenix_protocol::ItemSummary;

        crate::bookmark_preview::clear_cache();
        let dir =
            std::env::temp_dir().join(format!("suzaku-lock-bookmark-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url_path = dir.join("secret.url");
        std::fs::write(
            &url_path,
            "[InternetShortcut]\r\nURL=https://private.example.org/secret\r\n",
        )
        .expect("write secret bookmark");

        let item = ItemSummary {
            id: ItemId(11),
            name: "Secret Link".into(),
            ext: "url".into(),
            kind: MediaKind::Other,
            size_bytes: 64,
            width: 0,
            height: 0,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: true,
            folders: vec![FolderId(42)],
            thumbhash: None,
            palettes: Vec::new(),
        };

        let mut s = DesktopState {
            folders: vec![Folder {
                id: FolderId(42),
                eagle_id: None,
                parent_id: None,
                name: "Secret".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 1,
                eagle_extra_json: Some(r#"{"password":"secret"}"#.into()),
            }],
            ..DesktopState::default()
        };
        s.item_media_paths.insert(ItemId(11), (url_path.clone(), 0));
        s.touch_folder_tree();
        assert!(s.try_unlock_folder(FolderId(42), "secret"));

        assert!(matches!(
            crate::bookmark_preview::lookup_bookmark(&s, &item),
            crate::bookmark_preview::BookmarkLookup::Ready(_)
        ));
        assert_eq!(crate::bookmark_preview::cache_len(), 1);

        // Re-locking the folder clears cached bookmark entries immediately.
        s.lock_folder_again(FolderId(42));
        assert_eq!(
            crate::bookmark_preview::cache_len(),
            0,
            "lock_folder_again must clear bookmark preview cache"
        );
        assert_eq!(
            crate::bookmark_preview::lookup_bookmark(&s, &item),
            crate::bookmark_preview::BookmarkLookup::Locked
        );

        // Re-unlock, repopulate cache, and verify engage_lock clears it too.
        assert!(s.try_unlock_folder(FolderId(42), "secret"));
        assert!(matches!(
            crate::bookmark_preview::lookup_bookmark(&s, &item),
            crate::bookmark_preview::BookmarkLookup::Ready(_)
        ));
        assert_eq!(crate::bookmark_preview::cache_len(), 1);
        s.engage_lock_for_tests();
        assert_eq!(
            crate::bookmark_preview::cache_len(),
            0,
            "engage_lock must clear bookmark preview cache"
        );

        let _ = std::fs::remove_dir_all(&dir);
        crate::bookmark_preview::clear_cache();
    }

    #[test]
    fn folder_argon2_bounds_match_shared_policy_exactly() {
        let hash_for = |m_kib: u32, t: u32, pw: &str| {
            let params = Params::new(m_kib, t, 1, None).expect("argon2 params");
            hash_password(pw, params).expect("hash password")
        };

        // Below 1 MiB rejected (even in desktop test builds, unlike window lock's 8 KiB test shortcut).
        let below_floor = hash_for(512, 2, "secret");
        assert!(!DesktopState::verify_folder_password_value(
            &below_floor,
            "secret"
        ));
        assert_eq!(
            DesktopState::verify_folder_password_value(&below_floor, "secret"),
            phoenix_core::folder_lock::verify_folder_password(&below_floor, "secret")
        );

        // 1 MiB (t=1) and 128 MiB accepted identically across desktop and shared policy.
        let floor_hash = hash_for(1024, 1, "floor-secret");
        assert!(DesktopState::verify_folder_password_value(
            &floor_hash,
            "floor-secret"
        ));
        assert!(!DesktopState::verify_folder_password_value(
            &floor_hash,
            "wrong"
        ));

        let mid_128 = hash_for(128 * 1024, 1, "big-secret");
        assert!(DesktopState::verify_folder_password_value(
            &mid_128,
            "big-secret"
        ));
        assert_eq!(
            DesktopState::verify_folder_password_value(&mid_128, "big-secret"),
            phoenix_core::folder_lock::verify_folder_password(&mid_128, "big-secret")
        );

        // Above 256 MiB rejected without allocating.
        let over_cap = format!(
            "$argon2id$v=19$m={},t=1,p=1$c2FsdHlzYWx0eXNhbHQ$aGFzaGhhc2hoYXNoaGFzaGhhc2hoYXNoaGFzaGhh",
            phoenix_core::folder_lock::FOLDER_ARGON2_MAX_M_COST_KIB + 8
        );
        assert!(!DesktopState::verify_folder_password_value(
            &over_cap, "secret"
        ));
    }

    #[test]
    fn desktop_chain_relock_closes_ancestors_descendants_and_clears_active_panels() {
        use phoenix_core::{Folder, FolderId, ItemId};

        let make_folder = |id: u32, parent: Option<u32>, name: &str, pw: Option<&str>| Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: parent.map(FolderId),
            name: name.into(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 2,
            eagle_extra_json: pw.map(|p| format!(r#"{{"password":"{p}"}}"#)),
        };

        let mut s = DesktopState {
            folders: vec![
                make_folder(1, None, "Outer Vault", Some("outer")),
                make_folder(2, Some(1), "Plain Subfolder", None),
                make_folder(3, Some(2), "Inner Vault", Some("inner")),
                make_folder(4, Some(3), "Deep Leaf", None),
                make_folder(5, Some(1), "Sibling Vault", Some("sib")),
                make_folder(6, None, "Unrelated Vault", Some("other")),
                make_folder(7, None, "Public", None),
            ],
            ..DesktopState::default()
        };
        s.touch_folder_tree();

        // Unlock Outer (1), Inner (3), Sibling (5), and Unrelated (6).
        assert!(s.try_unlock_folder(FolderId(1), "outer"));
        assert!(s.try_unlock_folder(FolderId(3), "inner"));
        assert!(s.try_unlock_folder(FolderId(5), "sib"));
        assert!(s.try_unlock_folder(FolderId(6), "other"));

        // Every unlocked protected folder AND plain subfolder under one reports `can_relock_folder`.
        for id in [1, 2, 3, 4, 5, 6] {
            assert!(
                s.can_relock_folder(FolderId(id)),
                "folder {id} should be relockable"
            );
        }
        assert!(!s.can_relock_folder(FolderId(7)));

        // Populate active viewer, compare, selection, inspector, hover/preview, dialogs, and popovers.
        s.active_folder = Some(FolderId(2));
        s.active_subfolders = vec![FolderId(3)];
        s.board.select_single("42".into());
        s.selected_item = Some(ItemId(42));
        s.multi_selection.insert(ItemId(42));
        s.multi_selection.insert(ItemId(43));
        s.inspector_extra = Some(Default::default());
        s.inspector_editing_name = true;
        s.inspector_name_input = "secret-photo".into();
        s.inspector_name_edit = TextEdit::new("secret-photo");
        s.inspector_note_input = "secret note".into();
        s.inspector_note_edit = TextEdit::new("secret note");
        s.inspector_url_input = "https://secret.example".into();
        s.inspector_url_edit = TextEdit::new("https://secret.example");
        s.inspector_tag_input = "secret-tag".into();
        s.inspector_tag_edit = TextEdit::new("secret-tag");
        s.folder_description_target = Some(FolderId(2));
        s.folder_description_edit = TextEdit::new("secret folder notes");
        s.crumb_popover_open = true;
        s.dialog = Some(crate::dialogs::Dialog::RenameFolder(FolderId(2)));
        s.hovered_set = Some(FolderId(2));
        s.hovered_island_star = Some(5);
        s.island_tag_popover_open = true;
        s.viewer_open = true;
        s.viewer_pane_open = true;
        s.viewer_fullscreen = true;
        s.viewer_slideshow = true;
        s.viewer_compare_item = Some(ItemId(43));
        s.viewer_loupe_active = true;
        s.viewer_loupe_hovering = true;
        s.viewer_edit.eyedropper = true;
        s.viewer_edit.picked = Some(crate::viewer::edit::PickedColor {
            item: ItemId(42),
            rgb: [10, 20, 30],
        });
        s.viewer_edit.background = crate::viewer::edit::StageBackground::Checker;
        s.scrub
            .hover_enter(ItemId(42), std::path::PathBuf::from("secret.mp4"), 5_000);
        assert_eq!(s.scrub.hovered(), Some(ItemId(42)));

        // Case A: Re-locking plain subfolder 2 re-locks ancestor 1 AND nested child vaults 3 & 5,
        // keeps unrelated vault 6 unlocked, and clears all active panels/selection/viewer/preview.
        s.lock_folder_again(FolderId(2));
        assert!(s.is_folder_locked(FolderId(1)));
        assert!(s.is_folder_locked(FolderId(2)));
        assert!(s.is_folder_locked(FolderId(3)));
        assert!(s.is_folder_locked(FolderId(4)));
        assert!(s.is_folder_locked(FolderId(5)));
        assert!(!s.unlocked_folders.contains_key(&FolderId(1)));
        assert!(!s.unlocked_folders.contains_key(&FolderId(3)));
        assert!(!s.unlocked_folders.contains_key(&FolderId(5)));
        assert!(
            s.unlocked_folders.contains_key(&FolderId(6)),
            "unrelated vault stays unlocked"
        );
        assert_eq!(s.status_toast.as_deref(), Some("Locked “Outer Vault”"));

        // Verify all active viewer, selection, inspector, compare, dialog, popover, and hover/preview state cleared.
        assert!(s.selected_item.is_none());
        assert!(s.multi_selection.is_empty());
        assert!(s.selected_item_detail.is_none());
        assert!(s.inspector_extra.is_none());
        assert!(!s.inspector_editing_name);
        assert!(s.inspector_name_input.is_empty() && s.inspector_name_edit.text.is_empty());
        assert!(s.inspector_note_input.is_empty() && s.inspector_note_edit.text.is_empty());
        assert!(s.inspector_url_input.is_empty() && s.inspector_url_edit.text.is_empty());
        assert!(s.inspector_tag_input.is_empty() && s.inspector_tag_edit.text.is_empty());
        assert!(s.folder_description_target.is_none());
        assert!(s.folder_description_edit.text.is_empty());
        assert!(!s.crumb_popover_open);
        assert!(s.dialog.is_none());
        assert!(s.active_subfolders.is_empty());
        assert!(!s.board.has_selection());
        assert!(s.hovered_set.is_none());
        assert!(s.hovered_island_star.is_none());
        assert!(!s.island_tag_popover_open);
        assert!(s.scrub.hovered().is_none());
        assert!(!s.viewer_open);
        assert!(!s.viewer_pane_open);
        assert!(!s.viewer_fullscreen);
        assert!(!s.viewer_slideshow);
        assert!(s.viewer_compare_item.is_none());
        assert!(!s.viewer_loupe_active);
        assert!(!s.viewer_edit.eyedropper);
        assert!(s.viewer_edit.picked.is_none());
        assert_eq!(
            s.viewer_edit.background,
            crate::viewer::edit::StageBackground::Checker,
            "user viewer stage background preference is preserved"
        );

        // Case B: Unlocking Outer (1) alone leaves Inner (3) still locked -> `can_relock_folder`
        // is true for 1 & 2, false for still-locked 3 & 4!
        assert!(s.try_unlock_folder(FolderId(1), "outer"));
        assert!(s.can_relock_folder(FolderId(1)));
        assert!(s.can_relock_folder(FolderId(2)));
        assert!(!s.can_relock_folder(FolderId(3)));
        assert!(!s.can_relock_folder(FolderId(4)));

        // Unlock Inner (3) too, then re-lock Inner (3) -> both 1 and nested 3 re-lock and toast
        // reports the outermost locked vault ("Outer Vault").
        assert!(s.try_unlock_folder(FolderId(3), "inner"));
        assert!(s.can_relock_folder(FolderId(3)));
        assert!(s.can_relock_folder(FolderId(4)));
        s.lock_folder_again(FolderId(3));
        assert!(!s.unlocked_folders.contains_key(&FolderId(1)));
        assert!(!s.unlocked_folders.contains_key(&FolderId(3)));
        assert!(s.is_folder_locked(FolderId(1)));
        assert!(s.is_folder_locked(FolderId(3)));
        assert_eq!(s.status_toast.as_deref(), Some("Locked “Outer Vault”"));
    }

    #[test]
    fn rotating_or_clearing_folder_password_revokes_desktop_unlocks_immediately() {
        use phoenix_core::{Folder, FolderId, ItemId};
        let make_folder = |id: u32, name: &str, pw: Option<&str>| Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: None,
            name: name.into(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: id as i32,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 1,
            eagle_extra_json: pw.map(|p| format!(r#"{{"password":"{p}"}}"#)),
        };

        let mut s = DesktopState {
            folders: vec![
                make_folder(1, "Vault One", Some("old-secret")),
                make_folder(2, "Vault Two", Some("two-secret")),
            ],
            ..DesktopState::default()
        };
        s.touch_folder_tree();

        assert!(s.try_unlock_folder(FolderId(1), "old-secret"));
        assert!(s.try_unlock_folder(FolderId(2), "two-secret"));
        assert!(!s.is_folder_locked(FolderId(1)));
        assert!(!s.is_folder_locked(FolderId(2)));
        assert!(s.can_relock_folder(FolderId(1)));
        assert!(s.is_folder_directly_unlocked(FolderId(1)));

        s.selected_item = Some(ItemId(7));
        s.viewer_open = true;

        // 1. Rotate Vault One's password in the folder tree (e.g. synced/reloaded from disk).
        s.folders[0].eagle_extra_json = Some(r#"{"password":"rotated-secret"}"#.into());
        s.touch_folder_tree();

        // Vault One MUST be immediately locked again, its stale grant purged, and viewer/selection
        // cleared, while unrelated Vault Two stays unlocked.
        assert!(s.is_folder_locked(FolderId(1)));
        assert!(!s.can_relock_folder(FolderId(1)));
        assert!(!s.is_folder_directly_unlocked(FolderId(1)));
        assert!(!s.unlocked_folders.contains_key(&FolderId(1)));
        assert!(s.selected_item.is_none());
        assert!(!s.viewer_open);
        assert!(!s.is_folder_locked(FolderId(2)));
        assert!(s.is_folder_directly_unlocked(FolderId(2)));

        // Stale background unlock job completed against the OLD verifier MUST fail closed.
        let stale_fp = phoenix_core::folder_lock::VerifierFingerprint::from_verifier("old-secret");
        if let Ok(mut slot) = s.folder_unlock_job.lock() {
            *slot = Some((FolderId(1), stale_fp, true));
        }
        s.folder_unlock_busy = true;
        assert!(s.drain_folder_unlock_job());
        assert!(s.is_folder_locked(FolderId(1)));
        assert!(!s.unlocked_folders.contains_key(&FolderId(1)));

        // Unlocking with the new rotated password succeeds.
        assert!(s.try_unlock_folder(FolderId(1), "rotated-secret"));
        assert!(!s.is_folder_locked(FolderId(1)));

        // 2. Clearing Vault Two's password and later re-setting it to the exact same plaintext
        // MUST NOT resurrect the previously granted unlock.
        s.folders[1].eagle_extra_json = None;
        s.touch_folder_tree();
        assert!(!s.unlocked_folders.contains_key(&FolderId(2)));
        s.folders[1].eagle_extra_json = Some(r#"{"password":"two-secret"}"#.into());
        s.touch_folder_tree();
        assert!(
            s.is_folder_locked(FolderId(2)),
            "re-setting a cleared password must require a fresh unlock"
        );
    }

    #[test]
    fn engage_lock_and_folder_relock_cancel_batch_exports_and_clear_auto_filing_preview() {
        use phoenix_core::{Folder, FolderId};

        let mut s = DesktopState {
            folders: vec![Folder {
                id: FolderId(42),
                eagle_id: None,
                parent_id: None,
                name: "Secret".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 1,
                eagle_extra_json: Some(r#"{"password":"secret"}"#.into()),
            }],
            ..DesktopState::default()
        };
        s.touch_folder_tree();
        assert!(s.try_unlock_folder(FolderId(42), "secret"));

        // 1. Re-locking a folder raises export_cancel immediately.
        let export_token = Arc::new(std::sync::atomic::AtomicBool::new(false));
        s.export_cancel = Arc::clone(&export_token);
        s.lock_folder_again(FolderId(42));
        assert!(
            export_token.load(Ordering::Acquire),
            "lock_folder_again must cancel in-flight batch exports"
        );

        // 2. App lock raises export_cancel and clears auto_filing.preview.
        let export_token2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        s.export_cancel = Arc::clone(&export_token2);
        s.auto_filing.preview = Some(crate::auto_filing_ui::DesktopPreviewState {
            title: "Preview".into(),
            report: crate::library::AutoFilingPreviewReport::default(),
        });
        s.engage_lock_for_tests();
        assert!(
            export_token2.load(Ordering::Acquire),
            "engage_lock must cancel in-flight batch exports"
        );
        assert!(
            s.auto_filing.preview.is_none(),
            "engage_lock must clear auto_filing.preview"
        );
    }

    #[test]
    fn app_lock_and_stale_unlock_pruning_reset_locked_folder_tag_recursive_counts() {
        use phoenix_core::{FolderId, TagId};
        let _guard = crate::viewer::edit::global_grayscale_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let dir = std::env::temp_dir().join(format!(
            "phoenix-app-lock-tag-counts-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("library.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).expect("open");
            db.conn()
                .execute_batch(
                    "INSERT INTO folders (id, name, modified_at_ms, eagle_extra_json)
                     VALUES (1, 'Public', 1, NULL),
                            (2, 'Secret', 1, '{\"password\":\"secret\"}');
                     INSERT INTO tags (id, name, parent_id) VALUES (1, 'lighting', NULL), (2, 'rim', 1);
                     INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms, trashed_at_ms)
                     VALUES (1, 'e1', 'pub', 'jpg', 'image', 100, 1, 1, NULL),
                            (2, 'e2', 'sec', 'jpg', 'image', 100, 2, 2, NULL);
                     INSERT INTO item_folders (item_id, folder_id) VALUES (1, 1), (2, 2);
                     INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                     VALUES (1, 1, 0, 'user', 1), (2, 2, 0, 'user', 1);",
                )
                .unwrap();
        }
        let lib = crate::library::LiveLibrary::open(&db_path).expect("live");
        let boot = lib.bootstrap().expect("bootstrap");
        let mut s = DesktopState::from_library(Arc::new(lib), boot);

        // Unlock Secret folder -> recursive counts include both items (lighting = 2, rim = 1).
        assert!(s.try_unlock_folder(FolderId(2), "secret"));
        s.refresh_tag_recursive_counts();
        assert_eq!(s.tag_recursive_counts.get(&TagId(1)), Some(&2));
        assert_eq!(s.tag_recursive_counts.get(&TagId(2)), Some(&1));

        // 1. Engaging app lock clears unlocked folders and refreshes tag counts to exclude Secret.
        s.engage_lock_for_tests();
        assert_eq!(
            s.tag_recursive_counts.get(&TagId(1)),
            Some(&1),
            "app lock must exclude locked-folder items from parent tag count"
        );
        assert_eq!(
            s.tag_recursive_counts.get(&TagId(2)),
            None,
            "app lock must drop counts for tags only on locked-folder items"
        );

        // 2. Re-unlock, then change the folder's password so prune_stale_folder_unlocks revokes it.
        s.lock.locked = false;
        assert!(s.try_unlock_folder(FolderId(2), "secret"));
        s.refresh_tag_recursive_counts();
        assert_eq!(s.tag_recursive_counts.get(&TagId(1)), Some(&2));
        assert_eq!(s.tag_recursive_counts.get(&TagId(2)), Some(&1));

        let secret = s
            .folders
            .iter_mut()
            .find(|f| f.id == FolderId(2))
            .expect("secret folder");
        secret.eagle_extra_json = Some(r#"{"password":"rotated"}"#.into());
        s.touch_folder_tree();
        s.prune_stale_folder_unlocks();
        assert_eq!(
            s.tag_recursive_counts.get(&TagId(1)),
            Some(&1),
            "stale unlock pruning must exclude newly re-locked folder items"
        );
        assert_eq!(s.tag_recursive_counts.get(&TagId(2)), None);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn app_lock_then_unlock_clears_relocked_vault_items_selection_and_duplicates() {
        use phoenix_core::{FolderId, ItemId};
        let dir = std::env::temp_dir().join(format!(
            "phoenix-app-lock-relock-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("library.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).expect("open");
            db.conn()
                .execute_batch(
                    "INSERT INTO folders (id, name, modified_at_ms, eagle_extra_json)
                     VALUES (1, 'Public', 1, NULL),
                            (2, 'Vault', 1, '{\"password\":\"vaultpw\"}');
                     INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, blake3_hash, created_at_ms, modified_at_ms, trashed_at_ms)
                     VALUES (1, 'e1', 'pub-photo', 'jpg', 'image', 100, X'01020304', 1, 1, NULL),
                            (2, 'e2', 'vault-photo', 'jpg', 'image', 100, X'01020304', 2, 2, NULL);
                     INSERT INTO item_folders (item_id, folder_id) VALUES (1, 1), (2, 2);",
                )
                .unwrap();
        }
        let lib = crate::library::LiveLibrary::open(&db_path).expect("live");
        let boot = lib.bootstrap().expect("bootstrap");
        let mut s = DesktopState::from_library(Arc::new(lib), boot);
        s.refresh_live_query();
        s.refresh_counts();
        assert_eq!(s.total_items, 1, "locked vault item excluded initially");
        assert!(s.store.index_of(ItemId(2)).is_none());

        // Unlock vault, select the vault item, populate duplicate groups.
        assert!(s.try_unlock_folder(FolderId(2), "vaultpw"));
        assert_eq!(s.total_items, 2);
        assert!(s.store.index_of(ItemId(2)).is_some());
        s.select_single(ItemId(2));
        assert_eq!(s.selected_item, Some(ItemId(2)));
        assert_eq!(
            s.selected_item_detail.as_ref().map(|d| d.id),
            Some(ItemId(2))
        );
        s.reload_duplicates();
        assert_eq!(
            s.duplicate_groups.len(),
            1,
            "unlocked vault duplicate visible"
        );

        let detail_gen_before = s.detail_generation.load(Ordering::SeqCst);
        let dup_gen_before = s.duplicates_generation;

        // Engage App Lock, then unlock App Lock.
        s.engage_lock_for_tests();
        assert!(s.lock.locked);
        s.lock.locked = false;

        assert!(s.unlocked_folders.is_empty(), "vault stays re-locked");
        assert!(
            s.store.index_of(ItemId(2)).is_none(),
            "vault item must not remain in grid after app lock -> unlock"
        );
        assert_eq!(s.selected_item, None);
        assert!(s.selected_item_detail.is_none());
        assert!(s.inspector_extra.is_none());
        assert!(
            s.duplicate_groups.is_empty(),
            "duplicate_groups must be cleared on app lock"
        );
        assert_eq!(
            s.total_items, 1,
            "sidebar count must exclude relocked vault"
        );
        assert!(
            s.detail_generation.load(Ordering::SeqCst) > detail_gen_before,
            "detail_generation must bump so in-flight vault details drop"
        );
        assert!(
            s.duplicates_generation > dup_gen_before,
            "duplicates_generation must bump so in-flight vault scans drop"
        );

        // Selecting the re-locked item directly (e.g. from a stale UI callback) must be refused.
        s.select_single(ItemId(2));
        assert_eq!(s.selected_item, None);
        assert!(s.selected_item_detail.is_none());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cold_launch_from_library_excludes_locked_folder_counts_without_refresh() {
        let dir = std::env::temp_dir().join(format!(
            "phoenix-cold-launch-counts-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("library.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).expect("open");
            db.conn()
                .execute_batch(
                    "INSERT INTO folders (id, parent_id, name, modified_at_ms, eagle_extra_json)
                     VALUES (1, NULL, 'Public', 1, NULL),
                            (2, NULL, 'Vault', 1, '{\"password\":\"pw\"}'),
                            (3, 2, 'NestedVault', 1, NULL);
                     INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, favourite, created_at_ms, modified_at_ms, trashed_at_ms)
                     VALUES (1, 'e1', 'pub-a', 'jpg', 'image', 100, 1, 1, 1, NULL),
                            (2, 'e2', 'pub-trash', 'jpg', 'image', 100, 0, 2, 2, 100),
                            (3, 'e3', 'vault-direct', 'jpg', 'image', 100, 1, 3, 3, NULL),
                            (4, 'e4', 'vault-nested', 'jpg', 'image', 100, 1, 4, 4, NULL),
                            (5, 'e5', 'vault-trash', 'jpg', 'image', 100, 0, 5, 5, 200);
                     INSERT INTO item_folders (item_id, folder_id)
                     VALUES (1, 1), (2, 1), (3, 2), (4, 3), (5, 2);",
                )
                .unwrap();
        }
        let lib = crate::library::LiveLibrary::open(&db_path).expect("live");
        let boot = lib.bootstrap().expect("bootstrap");
        // Do NOT call refresh_counts(): bootstrap() itself must already exclude locked folders
        // and their descendants from every sidebar counter.
        let s = DesktopState::from_library(Arc::new(lib), boot);
        assert_eq!(s.total_items, 1, "cold launch total_items leaks locked");
        assert_eq!(s.recent_count, 1, "cold launch recent_count leaks locked");
        assert_eq!(
            s.favourites_count, 1,
            "cold launch favourites_count leaks locked"
        );
        assert_eq!(
            s.untagged_count, 1,
            "cold launch untagged_count leaks locked"
        );
        assert_eq!(s.trash_count, 1, "cold launch trash_count leaks locked");
        assert_eq!(s.unsorted_count, 0);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn duplicates_view_refreshes_on_folder_unlock_relock_and_app_lock_unlock() {
        use phoenix_core::FolderId;
        let dir = std::env::temp_dir().join(format!(
            "phoenix-dup-lock-refresh-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("library.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).expect("open");
            db.conn()
                .execute_batch(
                    "INSERT INTO folders (id, name, modified_at_ms, eagle_extra_json)
                     VALUES (1, 'Public', 1, NULL),
                            (2, 'Vault', 1, '{\"password\":\"vaultpw\"}');
                     INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, blake3_hash, created_at_ms, modified_at_ms, trashed_at_ms)
                     VALUES (1, 'e1', 'pub-1', 'jpg', 'image', 100, X'01010101', 1, 1, NULL),
                            (2, 'e2', 'pub-2', 'jpg', 'image', 100, X'01010101', 2, 2, NULL),
                            (3, 'e3', 'vault-1', 'jpg', 'image', 100, X'02020202', 3, 3, NULL),
                            (4, 'e4', 'vault-2', 'jpg', 'image', 100, X'02020202', 4, 4, NULL);
                     INSERT INTO item_folders (item_id, folder_id)
                     VALUES (1, 1), (2, 1), (3, 2), (4, 2);",
                )
                .unwrap();
        }
        let lib = crate::library::LiveLibrary::open(&db_path).expect("live");
        let boot = lib.bootstrap().expect("bootstrap");
        let mut s = DesktopState::from_library(Arc::new(lib), boot);
        s.active_view = crate::state::ActiveView::Duplicates;
        s.reload_duplicates();
        assert_eq!(
            s.duplicate_groups.len(),
            1,
            "initially only public duplicate group is visible"
        );

        // Unlocking vault refreshes ActiveView::Duplicates automatically.
        assert!(s.try_unlock_folder(FolderId(2), "vaultpw"));
        assert_eq!(
            s.duplicate_groups.len(),
            2,
            "unlocking vault folder must refresh Duplicates view"
        );

        // Re-locking vault refreshes ActiveView::Duplicates back to public-only.
        s.lock_folder_again(FolderId(2));
        assert_eq!(
            s.duplicate_groups.len(),
            1,
            "re-locking vault folder must refresh Duplicates view to public items"
        );

        // Re-unlock vault, engage App Lock, then unlock App Lock via drain_lock_job.
        assert!(s.try_unlock_folder(FolderId(2), "vaultpw"));
        assert_eq!(s.duplicate_groups.len(), 2);
        s.engage_lock_for_tests();
        assert!(s.lock.locked);
        assert!(s.duplicate_groups.is_empty());

        *s.lock.job.lock().unwrap() = Some(LockJobResult::Unlock(true));
        assert!(s.drain_lock_job());
        assert!(!s.lock.locked);
        assert_eq!(
            s.duplicate_groups.len(),
            1,
            "App Lock unlock must repopulate Duplicates view with public groups only"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn re_locking_vault_clears_tag_popup_cache_and_target() {
        let mut s = DesktopState::default();
        s.tag_catalog.insert(
            phoenix_core::TagId(1),
            crate::state::TagDisplayInfo {
                name: "vault-secret-tag".to_string(),
                group: String::new(),
            },
        );
        s.tag_field_focus(
            crate::tag_suggest::TagFieldTarget::Item(phoenix_core::ItemId(42)),
            true,
        );
        s.inspector_tag_input = "vault".to_string();
        s.tag_field_typed();
        assert!(s.tag_popup_visible());
        assert_eq!(s.tag_popup_cached_rows().len(), 1);
        assert_eq!(
            s.tag_popup.target,
            Some(crate::tag_suggest::TagFieldTarget::Item(
                phoenix_core::ItemId(42)
            ))
        );

        s.clear_locked_folder_ui_state();
        assert_eq!(s.tag_popup.target, None);
        assert!(!s.tag_popup.focused);
        assert!(!s.tag_popup_visible());
        assert!(
            s.tag_popup_cached_rows().is_empty(),
            "vault tag suggestions must be wiped on re-lock"
        );
    }
}
