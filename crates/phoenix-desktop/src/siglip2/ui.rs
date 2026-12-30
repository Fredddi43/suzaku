//! AI Settings → Local → Visual Search (SigLIP2) card.
//!
//! Displays on-device model status (Not Installed / Checking / Downloading with stage + byte
//! progress + Pause/Cancel / Paused / Ready / Error), indexing progress (`indexed / total`),
//! Pause / Resume / Clear Index buttons, and Verify & Repair / Remove Model actions.

use rune::{El, col, el, row, text};

use super::{Stage, Status};
use crate::ai_settings::human_bytes;
use crate::ai_settings_ui::{folder_row, progress_bar};
use crate::assets;
use crate::settings::{card, setting_row, small_button, status_badge_green};
use crate::settings_sections::{card_title, divider};
use crate::state::DesktopState;
use crate::theme::{GAP_INLINE, PhoenixTheme, TYPE_META, TYPE_MICRO_SEMIBOLD};

fn note(label: impl Into<String>, color: rune::Color) -> El {
    text(label.into())
        .font(TYPE_META)
        .color(color)
        .w_full()
        .wrap()
}

fn badge(label: impl Into<String>, theme: &PhoenixTheme) -> El {
    el().px(7.0).py(2.0).radius(4.0).fill(theme.ctl).child(
        text(label.into())
            .font(TYPE_MICRO_SEMIBOLD)
            .color(theme.text_secondary),
    )
}

pub(crate) fn visual_search_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let status = state.siglip2_status();
    let ready = matches!(status, Status::Ready);
    let mut header = row()
        .w_full()
        .gap(GAP_INLINE)
        .center_y()
        .child(card_title("Visual Search (SigLIP2)", theme))
        .child(el().grow(1.0));
    header = match &status {
        Status::Ready => {
            header.child(status_badge_green("Ready", theme).key("set-ai-siglip2-badge-ready"))
        }
        Status::Missing => {
            header.child(badge("Not installed", theme).key("set-ai-siglip2-badge-missing"))
        }
        Status::Checking => {
            header.child(badge("Checking…", theme).key("set-ai-siglip2-badge-checking"))
        }
        Status::Running(..) => {
            header.child(badge("Downloading…", theme).key("set-ai-siglip2-badge-running"))
        }
        Status::Paused(_) => {
            header.child(badge("Paused", theme).key("set-ai-siglip2-badge-paused"))
        }
        Status::Failed(_) => header.child(badge("Error", theme).key("set-ai-siglip2-badge-error")),
    };

    let mut body = card(theme)
        .key("settings-ai-siglip2")
        .child(header)
        .child(note(
            "Search images by natural-language meaning and find conceptually similar pictures locally on this computer using quantized SigLIP2. Nothing leaves your device.",
            theme.text_secondary,
        ));

    let Some(install) = state.siglip2_install() else {
        if !ready {
            return body.child(note(
                "Local setup needs a supported 64-bit desktop and a writable data folder.",
                theme.text_secondary,
            ));
        }
        return ready_indexing_section(body, state, theme, false);
    };

    if !state.siglip2_running() {
        body = body.child(folder_row(state, theme).key("siglip2-model-folder"));
    }

    let start = |label| {
        small_button(
            "set-ai-siglip2-install",
            label,
            &assets::FOLDER_DOWNLOAD,
            theme,
        )
        .on_press(|s: &mut DesktopState| s.start_siglip2_setup())
    };
    let cancel = |label| {
        small_button("set-ai-siglip2-cancel", label, &assets::X_MARK, theme)
            .on_press(|s: &mut DesktopState| s.cancel_siglip2_setup())
    };

    match status {
        Status::Missing => {
            body = body
                .child(note(
                    format!(
                        "{} download from Hugging Face (pinned commit, SHA256-verified). Shares ONNX Runtime with WD3 if already installed.",
                        human_bytes(install.download_bytes())
                    ),
                    theme.text_tertiary,
                ))
                .child(
                    row()
                        .key("siglip2-setup-actions")
                        .w_full()
                        .gap(GAP_INLINE)
                        .center_y()
                        .child(start("Download and set up SigLIP2")),
                );
        }
        Status::Checking => {
            body = body.child(note("Checking the model and runtime…", theme.text_tertiary));
        }
        Status::Running(stage, control) => {
            let label = match stage {
                Stage::Runtime => "ONNX Runtime",
                Stage::Tokenizer => "Tokenizer",
                Stage::VisionModel => "Vision model",
                Stage::TextModel => "Text model",
                Stage::Testing => "Testing local inference",
            };
            let total = control.total();
            let done = control.downloaded();
            let message = if control.is_cancelled() {
                "Cancelling…".into()
            } else if control.is_paused() {
                "Pausing…".into()
            } else if stage == Stage::Testing {
                "Testing SigLIP2 on a sample image and query…".into()
            } else if control.is_verifying() {
                format!("Verifying {label}…")
            } else if total == 0 {
                format!("Preparing {label}…")
            } else {
                format!(
                    "{label} · {:.0}% of {}",
                    100.0 * done as f64 / total as f64,
                    if total < 1_000_000 {
                        format!("{} KB", total / 1000)
                    } else {
                        human_bytes(total)
                    }
                )
            };
            body = body.child(note(message, theme.text_secondary).key("set-ai-siglip2-progress"));
            if stage == Stage::Testing || control.is_cancelled() || control.is_paused() {
                return body;
            }
            body = body
                .child(
                    progress_bar(done as f32 / total.max(1) as f32, theme)
                        .key("siglip2-progress-bar"),
                )
                .child(
                    row()
                        .key("siglip2-setup-actions")
                        .w_full()
                        .gap(GAP_INLINE)
                        .center_y()
                        .child(
                            small_button(
                                "set-ai-siglip2-pause-dl",
                                "Pause",
                                &assets::PAUSE_FILLED,
                                theme,
                            )
                            .on_press(move |_: &mut DesktopState| control.pause()),
                        )
                        .child(cancel("Cancel")),
                );
        }
        Status::Paused(_) => {
            body = body
                .child(note(
                    "Download paused. Resume from where you left off.",
                    theme.text_secondary,
                ))
                .child(
                    row()
                        .key("siglip2-setup-actions")
                        .w_full()
                        .gap(GAP_INLINE)
                        .center_y()
                        .child(start("Resume"))
                        .child(cancel("Cancel")),
                );
        }
        Status::Failed(msg) => {
            body = body
                .child(note(msg, theme.destructive).key("set-ai-siglip2-error"))
                .child(
                    row()
                        .key("siglip2-setup-actions")
                        .w_full()
                        .gap(GAP_INLINE)
                        .center_y()
                        .child(start("Retry setup"))
                        .child(cancel("Dismiss")),
                );
        }
        Status::Ready => {
            body = ready_indexing_section(body, state, theme, true);
        }
    }
    body
}

fn ready_indexing_section(
    mut body: El,
    state: &DesktopState,
    theme: &PhoenixTheme,
    can_manage_model: bool,
) -> El {
    let idx = state.siglip2_backfill_status();
    let up_to_date = idx.indexed >= idx.total_eligible
        && idx.pending == 0
        && idx.in_flight == 0
        && !idx.paused
        && !idx.running;

    let progress_desc = if state.live_library.is_none() {
        "Open a library to index images for Visual meaning search.".to_string()
    } else if idx.total_eligible == 0 {
        "No eligible still images to index.".to_string()
    } else {
        let state_word = if state.is_read_only() {
            "Read-only"
        } else if idx.cap_reached {
            "Limit reached"
        } else if idx.paused {
            "Paused"
        } else if idx.running {
            "Indexing…"
        } else if up_to_date {
            "Up to date"
        } else {
            "Idle"
        };
        format!(
            "{}/{} images indexed · {}",
            idx.indexed, idx.total_eligible, state_word
        )
    };

    let index_control = if state.is_read_only() {
        badge("Read-only", theme).key("set-ai-siglip2-readonly")
    } else if state.live_library.is_none() {
        badge("No library", theme)
    } else if idx.paused {
        small_button(
            "set-ai-siglip2-resume",
            "Resume",
            &assets::PLAY_FILLED,
            theme,
        )
        .on_press(|s: &mut DesktopState| s.toggle_siglip2_paused())
    } else if idx.running || idx.pending > 0 || idx.indexed < idx.total_eligible {
        small_button(
            "set-ai-siglip2-pause",
            "Pause",
            &assets::PAUSE_FILLED,
            theme,
        )
        .on_press(|s: &mut DesktopState| s.toggle_siglip2_paused())
    } else {
        badge("Up to date", theme).key("set-ai-siglip2-up-to-date")
    };

    body = body.child(divider(theme)).child(setting_row(
        "Library index",
        &progress_desc,
        index_control,
        theme,
    ));

    if idx.total_eligible > 0 {
        let denom = idx.total_eligible.min(idx.max_items as u64).max(1);
        let fraction = (idx.indexed.min(denom) as f32) / (denom as f32);
        body = body.child(progress_bar(fraction, theme).key("set-ai-siglip2-index-progress"));
    }

    if idx.cap_reached {
        body = body.child(
            note(
                format!(
                    "Reached the {}-image memory cap for Visual Search. Existing embeddings stay searchable; clear the index to re-index from scratch.",
                    idx.max_items
                ),
                theme.text_secondary,
            )
            .key("set-ai-siglip2-cap-notice"),
        );
    }

    let mut actions = row()
        .key("set-ai-siglip2-actions")
        .w_full()
        .flex_wrap()
        .gap(GAP_INLINE)
        .center_y();

    if state.live_library.is_some() && !state.is_read_only() && !state.is_locked() {
        if state.siglip2_clear_confirm {
            body = body.child(
                note(
                    "Clear all stored visual embeddings for this library? Images will be re-indexed in the background.",
                    theme.destructive,
                )
                .key("set-ai-siglip2-clear-warning"),
            );
            actions = actions
                .child(
                    small_button(
                        "set-ai-siglip2-clear-confirm",
                        "Confirm clear",
                        &assets::TRASH,
                        theme,
                    )
                    .on_press(|s: &mut DesktopState| s.confirm_clear_siglip2_index()),
                )
                .child(
                    small_button(
                        "set-ai-siglip2-clear-cancel",
                        "Cancel",
                        &assets::X_MARK,
                        theme,
                    )
                    .on_press(|s: &mut DesktopState| s.siglip2_clear_confirm = false),
                );
        } else {
            actions = actions.child(
                small_button(
                    "set-ai-siglip2-clear-index",
                    "Clear index",
                    &assets::TRASH,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.siglip2_clear_confirm = true),
            );
        }
    }

    if can_manage_model {
        actions = actions
            .child(
                small_button(
                    "set-ai-siglip2-repair",
                    "Verify and repair",
                    &assets::REFRESH,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.start_siglip2_setup()),
            )
            .child(
                small_button(
                    "set-ai-siglip2-remove",
                    "Remove model",
                    &assets::X_MARK,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.remove_siglip2_model()),
            );
    }

    body.child(col().w_full().child(actions))
}
