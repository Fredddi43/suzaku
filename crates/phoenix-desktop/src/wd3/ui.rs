//! Settings → Auto-Tagging. Only image tagging uses the local model. The
//! separate metadata action never needs a model, an account or an API key.
use crate::ai_settings::human_bytes;
use crate::ai_settings_ui::{folder_row, progress_bar};
use crate::assets;
use crate::settings::{
    card, segmented_control, setting_row, small_button, status_badge_green, toggle_switch,
};
use crate::settings_sections::{card_title, divider};
use crate::state::DesktopState;
use crate::theme::{GAP_INLINE, PhoenixTheme, TYPE_META};
use rune::{El, col, el, row, text};

use super::{Stage, Status};

fn note(label: impl Into<String>, color: rune::Color) -> El {
    text(label.into())
        .font(TYPE_META)
        .color(color)
        .w_full()
        .wrap()
}

fn setup_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let status = state.wd3_status();
    let ready = matches!(status, Status::Ready);
    let mut header = row()
        .w_full()
        .gap(GAP_INLINE)
        .center_y()
        .child(card_title("WD3 · EVA02 Large", theme))
        .child(el().grow(1.0));
    if ready {
        header = header.child(status_badge_green("Ready", theme).key("set-autotag-engine"));
    }
    let mut body = card(theme).key("set-autotag-setup")
        .child(header)
        .child(note("Suggest tags from the picture itself. Best for illustrations and anime. Images stay on this computer.", theme.text_secondary));
    let Some(install) = state.wd3_install() else {
        return body.child(note(
            "Local setup needs a supported 64-bit desktop and a writable data folder.",
            theme.text_secondary,
        ));
    };
    if !state.wd3_running() {
        body = body.child(folder_row(state, theme).key("wd3-model-folder"));
    }
    let mut actions = row()
        .key("wd3-setup-actions")
        .w_full()
        .gap(GAP_INLINE)
        .center_y();
    let start = |label| {
        small_button(
            "set-autotag-install",
            label,
            &assets::FOLDER_DOWNLOAD,
            theme,
        )
        .on_press(|s: &mut DesktopState| s.start_wd3_setup())
    };
    let cancel = |label| {
        small_button("set-autotag-cancel", label, &assets::X_MARK, theme)
            .on_press(|s: &mut DesktopState| s.cancel_wd3_setup())
    };
    match status {
        Status::Missing => {
            body = body.child(note(format!("{} download from Hugging Face and GitHub. Includes the model, tag list and ONNX Runtime for CPU.", human_bytes(install.download_bytes())), theme.text_tertiary));
            actions = actions.child(start("Download and set up WD3"));
        }
        Status::Checking => {
            return body.child(note("Checking the model and runtime…", theme.text_tertiary));
        }
        Status::Running(stage, control) => {
            let label = match stage {
                Stage::Runtime => "ONNX Runtime",
                Stage::Vocabulary => "Tag list",
                Stage::Model => "WD3 model",
                Stage::Testing => "Testing local inference",
            };
            let total = control.total();
            let done = control.downloaded();
            let message = if control.is_cancelled() {
                "Cancelling…".into()
            } else if control.is_paused() {
                "Pausing…".into()
            } else if stage == Stage::Testing {
                "Testing WD3 on a sample image…".into()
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
            body = body.child(note(message, theme.text_secondary).key("set-autotag-progress"));
            if stage == Stage::Testing || control.is_cancelled() || control.is_paused() {
                return body;
            }
            body = body.child(
                progress_bar(done as f32 / total.max(1) as f32, theme).key("wd3-progress-bar"),
            );
            actions = actions
                .child(
                    small_button("set-autotag-pause", "Pause", &assets::PAUSE_FILLED, theme)
                        .on_press(move |_: &mut DesktopState| control.pause()),
                )
                .child(cancel("Cancel"));
        }
        Status::Paused(_) => {
            body = body.child(note(
                "Download paused. Resume from where you left off.",
                theme.text_secondary,
            ));
            actions = actions.child(start("Resume")).child(cancel("Cancel"));
        }
        Status::Failed(msg) => {
            body = body.child(note(msg, theme.destructive).key("set-autotag-error"));
            actions = actions.child(start("Retry setup")).child(cancel("Dismiss"));
        }
        Status::Ready => {
            body = body.child(note(
                "ONNX Runtime · CPU. Select images, then choose Auto-Tag to review suggested tags.",
                theme.text_secondary,
            ));
            actions = actions.child(
                small_button(
                    "set-autotag-repair",
                    "Verify and repair",
                    &assets::REFRESH,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.start_wd3_setup()),
            );
        }
    }
    body.child(actions)
}

pub(crate) fn auto_tagging_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let prefs = &state.prefs;
    let mut body = col().w_full().min_w(0.0).gap(14.0);
    if !crate::plugins::is_plugin_installed(crate::autotagger::PLUGIN_ID) {
        return body.child(card(theme).child(setting_row(
            "Suzaku Autotagger is not installed",
            "Install Suzaku Autotagger from Settings → Plugins → Plugin Store (Fredddi43/suzaku-plugins) to set up local image tagging.",
            small_button(
                "set-autotag-open-store",
                "Open Plugin Store",
                &assets::PUZZLE,
                theme,
            )
            .on_press(|s: &mut DesktopState| {
                s.open_settings(crate::state::SettingsTab::Plugins);
            }),
            theme,
        )));
    }
    if !crate::plugins::is_plugin_enabled(state, crate::autotagger::PLUGIN_ID) {
        return body.child(card(theme).child(setting_row(
            "Suzaku Autotagger is disabled",
            "Enable the plugin to set up local image tagging.",
            small_button("set-autotag-enable", "Enable", &assets::PUZZLE, theme).on_press(
                |s: &mut DesktopState| {
                    crate::plugins::set_plugin_enabled(s, crate::autotagger::PLUGIN_ID, true);
                    s.refresh_wd3();
                },
            ),
            theme,
        )));
    }
    body = body.child(setup_card(state, theme));
    let general = (prefs.auto_tag_general_threshold * 100.0).round() as i32;
    let character = (prefs.auto_tag_character_threshold * 100.0).round() as i32;
    let mut review = card(theme)
        .child(card_title("Review tags", theme))
        .child(note(
            "You choose which tags to keep. A higher threshold shows fewer predictions.",
            theme.text_secondary,
        ))
        .child(setting_row(
            "General tags",
            "Minimum confidence for objects, colours and other details.",
            segmented_control(
                "set-autotag-thresh",
                general,
                &[("25%", 25), ("35%", 35), ("50%", 50), ("70%", 70)],
                theme,
                |s, n| {
                    s.prefs.auto_tag_general_threshold = n as f32 / 100.0;
                    s.save_prefs();
                },
            ),
            theme,
        ))
        .child(divider(theme))
        .child(setting_row(
            "Character names",
            "Minimum confidence for named characters.",
            segmented_control(
                "set-autotag-character",
                character,
                &[("70%", 70), ("85%", 85), ("90%", 90), ("95%", 95)],
                theme,
                |s, n| {
                    s.prefs.auto_tag_character_threshold = n as f32 / 100.0;
                    s.save_prefs();
                },
            ),
            theme,
        ))
        .child(divider(theme))
        .child(setting_row(
            "Save as suggestions",
            "Keep approved tags pending in the inspector until confirmed.",
            toggle_switch(
                "set-autotag-stage",
                "Save as suggestions",
                prefs.auto_tag_stage_as_suggestions,
                theme,
                |s| {
                    s.prefs.auto_tag_stage_as_suggestions = !s.prefs.auto_tag_stage_as_suggestions;
                    s.save_prefs();
                },
            ),
            theme,
        ));
    if state.wd3_ready() || prefs.wd3_review_on_import {
        review = review.child(divider(theme)).child(setting_row(
            "Review after import",
            "Prepare tags when you import images manually. Nothing is saved until you review them.",
            toggle_switch(
                "set-autotag-import",
                "Review after import",
                prefs.wd3_review_on_import,
                theme,
                |s| {
                    s.prefs.wd3_review_on_import = !s.prefs.wd3_review_on_import;
                    s.save_prefs();
                },
            ),
            theme,
        ));
    }
    body.child(review).child(
        card(theme).child(setting_row(
            "Library tagging",
            "Use the separate Autotagger runner for videos, GPU models and folder rules.",
            small_button("set-autotag-runner", "Open plugin", &assets::PUZZLE, theme)
                .on_press(|s: &mut DesktopState| s.open_runner_panel(crate::autotagger::PLUGIN_ID)),
            theme,
        )),
    )
}
