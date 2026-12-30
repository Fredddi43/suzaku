//! The cards of Settings → AI Models: provider accounts, the add / edit form, per-task model
//! picks, and local models. Rendering only: the behaviour lives in `ai_settings` and `ai_models`.

use phoenix_ai::llama_runtime::Backend;
use phoenix_ai::local_models::{CATALOG, LocalKind};
use phoenix_ai::providers::{ProviderGroup, REGISTRY, Verification};
use rune::{Tx, col, el, icon, row, text, text_input};

use crate::ai_settings::{
    AiPendingDelete, AiTask, DlPhase, LocalSelection, ServerPhase, catalog_summary, human_bytes,
    provider_host, provider_is_remote,
};
use crate::assets;
use crate::prefs_ext::AiProvider;
use crate::settings::{card, field_label, segmented_control, setting_row, small_button};
use crate::settings_sections::{card_title, divider, form_field, password_field};
use crate::state::DesktopState;
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_META, TYPE_META_MEDIUM, TYPE_MICRO, TYPE_MICRO_SEMIBOLD,
    rgba,
};

fn good(theme: &PhoenixTheme) -> rune::Color {
    if theme.dark {
        rgba(134, 239, 172, 1.0)
    } else {
        rgba(21, 128, 61, 1.0)
    }
}

fn bad(theme: &PhoenixTheme) -> rune::Color {
    if theme.dark {
        rgba(248, 113, 113, 1.0)
    } else {
        rgba(185, 28, 28, 1.0)
    }
}

fn caution(theme: &PhoenixTheme) -> rune::Color {
    if theme.dark {
        rgba(251, 191, 36, 1.0)
    } else {
        rgba(161, 98, 7, 1.0)
    }
}

fn note(label: impl Into<String>, color: rune::Color) -> rune::El {
    text(label.into())
        .font(TYPE_META)
        .color(color)
        .w_full()
        .wrap()
}

fn delete_confirm_bar(
    bar_key: String,
    message: String,
    confirm_key: String,
    confirm_label: &'static str,
    cancel_key: String,
    on_confirm: impl Fn(&mut DesktopState) + 'static,
    theme: &PhoenixTheme,
) -> rune::El {
    col()
        .key(bar_key)
        .w_full()
        .min_w(0.0)
        .px(10.0)
        .py(8.0)
        .gap(8.0)
        .radius(7.0)
        .fill(rgba(239, 68, 68, 0.10))
        .border(1.0, rgba(239, 68, 68, 0.35))
        .child(
            text(message)
                .font(TYPE_META)
                .color(theme.text_primary)
                .w_full()
                .min_w(0.0)
                .wrap(),
        )
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(ui::GAP_INLINE)
                .child(
                    small_button(confirm_key, confirm_label, &assets::TRASH, theme)
                        .on_press(on_confirm),
                )
                .child(
                    small_button(cancel_key, "Keep", &assets::X_MARK, theme)
                        .on_press(|s: &mut DesktopState| s.cancel_pending_ai_delete()),
                ),
        )
}

fn badge(label: impl Into<String>, theme: &PhoenixTheme) -> rune::El {
    row()
        .h(20.0)
        .px(7.0)
        .center()
        .radius(10.0)
        .fill(theme.ctl)
        .border(1.0, theme.border)
        .child(
            text(label.into())
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.text_secondary),
        )
}

/// A selectable pill (provider or preset choice).
fn chip(key: String, label: String, selected: bool, theme: &PhoenixTheme) -> rune::El {
    row()
        .key(key)
        .h(28.0)
        .px(10.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .radius(7.0)
        .continuous_corners()
        .role("button")
        .label(label.clone())
        .focusable(true)
        .checked(selected)
        .press_scale(0.96)
        .fill(if selected { theme.selrow } else { theme.ctl })
        .hover_fill(if selected {
            theme.selrow
        } else {
            theme.ctl_strong
        })
        .border(1.0, if selected { theme.accent } else { theme.border })
        .child(
            text(label)
                .font(crate::theme::TYPE_META_MEDIUM)
                .color(if selected {
                    theme.text_primary
                } else {
                    theme.text_secondary
                }),
        )
}

pub(crate) fn progress_bar(fraction: f32, theme: &PhoenixTheme) -> rune::El {
    let f = fraction.clamp(0.0, 1.0);
    row()
        .w_full()
        .h(6.0)
        .radius(3.0)
        .fill(theme.ctl_strong)
        .child(
            el().h(6.0)
                .radius(3.0)
                .fill(theme.accent)
                .grow(f.max(0.0005)),
        )
        .child(el().h(6.0).grow((1.0 - f).max(0.0005)))
}

fn text_field(
    key: &'static str,
    placeholder: &'static str,
    edit: &rune::TextEdit,
    bind: fn(&mut DesktopState) -> &mut rune::TextEdit,
    theme: &PhoenixTheme,
) -> rune::El {
    row()
        .w_full()
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(7.0)
        .fill(theme.ctl)
        .border(1.0, theme.border)
        .child(
            text_input(edit, TYPE_META)
                .key(key)
                .label(placeholder)
                .single_line()
                .h(24.0)
                .align_y(rune::Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .fill(rune::Color::TRANSPARENT)
                .focusable(true)
                .placeholder(placeholder, theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(bind),
        )
}

// ── Providers ────────────────────────────────────────────────────────────────────────────

fn key_state(p: &AiProvider, theme: &PhoenixTheme) -> rune::El {
    let spec = p.spec();
    if !p.key_hint.is_empty() {
        return badge(format!("Key saved {}", p.key_hint), theme);
    }
    if !p.api_key_env.is_empty() {
        return badge(format!("Key from ${}", p.api_key_env), theme);
    }
    if spec.needs_key {
        return row()
            .h(20.0)
            .px(7.0)
            .center()
            .radius(10.0)
            .border(1.0, caution(theme))
            .child(
                text("No key yet")
                    .font(TYPE_MICRO_SEMIBOLD)
                    .color(caution(theme)),
            );
    }
    badge("No key needed", theme)
}

pub fn providers_card(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let ai = &state.prefs.ai_models;
    let shared = state.ai_rt.lock();
    let mut card_el = card(theme)
        .key("settings-ai-providers")
        .child(card_title("Providers", theme))
        .child(note(
            "Your accounts. Keys are kept in this computer's keychain: never in the settings file, an export, or a log.",
            theme.text_tertiary,
        ));
    if ai.providers.is_empty() {
        card_el = card_el.child(
            text("No providers yet. Pick one below, or import a config.")
                .key("set-ai-empty")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        );
    }
    for (index, p) in ai.providers.iter().enumerate() {
        let (id, id2, id3, id4, id5) = (
            p.id.clone(),
            p.id.clone(),
            p.id.clone(),
            p.id.clone(),
            p.id.clone(),
        );
        let busy = shared.busy.contains(&p.id);
        let spec = p.spec();
        if index > 0 {
            card_el = card_el.child(divider(theme));
        }
        let mut meta = format!("{} · {} model(s)", provider_host(p), p.models.len());
        if provider_is_remote(p) {
            meta.push_str(" · remote");
        } else {
            meta.push_str(" · this computer");
        }
        let status = shared.status.get(&p.id).map(|st| {
            note(
                st.text.clone(),
                if st.ok { good(theme) } else { bad(theme) },
            )
            .key(format!("set-ai-status-{}", p.id))
        });
        let mut actions = row().w_full().flex_wrap().gap(ui::GAP_INLINE).child(
            small_button(
                format!("set-ai-test-{}", p.id),
                if busy {
                    "Testing…"
                } else {
                    "Test connection"
                },
                &assets::BOLT,
                theme,
            )
            .on_press(move |s: &mut DesktopState| s.test_ai_provider(&id)),
        );
        if spec.lists_models() {
            actions = actions.child(
                small_button(
                    format!("set-ai-fetch-{}", p.id),
                    "Fetch models",
                    &assets::REFRESH,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| s.fetch_ai_models(&id2)),
            );
        }
        actions = actions.child(
            small_button(
                format!("set-ai-edit-{}", p.id),
                "Edit",
                &assets::SETTINGS_GEAR,
                theme,
            )
            .on_press(move |s: &mut DesktopState| s.edit_ai_provider(&id3)),
        );
        if !p.key_hint.is_empty() {
            actions = actions.child(
                small_button(
                    format!("set-ai-delkey-{}", p.id),
                    "Remove saved key",
                    &assets::LOCK_OPEN,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| s.request_delete_ai_key(&id4)),
            );
        }
        let confirm_bar = match state.ai_ui.pending_delete.as_ref() {
            Some(AiPendingDelete::Provider(pid)) if pid == &p.id => {
                let confirm_id = p.id.clone();
                Some(delete_confirm_bar(
                    format!("set-ai-remove-confirm-bar-{}", p.id),
                    format!(
                        "Remove {}? Its saved key and any task assignments using it will be cleared.",
                        p.name
                    ),
                    format!("set-ai-remove-confirm-{}", p.id),
                    "Confirm remove",
                    format!("set-ai-remove-cancel-{}", p.id),
                    move |s: &mut DesktopState| s.confirm_remove_ai_provider(&confirm_id),
                    theme,
                ))
            }
            Some(AiPendingDelete::ProviderKey(pid)) if pid == &p.id && !p.key_hint.is_empty() => {
                let confirm_id = p.id.clone();
                Some(delete_confirm_bar(
                    format!("set-ai-delkey-confirm-bar-{}", p.id),
                    format!(
                        "Remove the saved keychain key ({}) for {}?",
                        p.key_hint, p.name
                    ),
                    format!("set-ai-delkey-confirm-{}", p.id),
                    "Confirm remove key",
                    format!("set-ai-delkey-cancel-{}", p.id),
                    move |s: &mut DesktopState| s.confirm_delete_ai_key(&confirm_id),
                    theme,
                ))
            }
            _ => None,
        };
        card_el = card_el.child(
            col()
                .key(format!("set-ai-provider-{}", p.id))
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .gap(8.0)
                        .center_y()
                        .child(
                            text(p.name.clone())
                                .font(TYPE_BODY_MEDIUM)
                                .color(theme.text_primary)
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate(),
                        )
                        .child(key_state(p, theme))
                        .child(
                            el().key(format!("set-ai-remove-{}", p.id))
                                .size(26.0, 26.0)
                                .radius(ui::RADIUS_SMALL)
                                .center()
                                .role("button")
                                .label(format!("Remove provider {}", p.name))
                                .focusable(true)
                                .hover_fill(theme.hover)
                                .on_press(move |s: &mut DesktopState| {
                                    s.request_remove_ai_provider(&id5)
                                })
                                .child(icon(&assets::X_MARK, 12.0).color(theme.text_secondary)),
                        ),
                )
                .child(
                    text(meta)
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .w_full()
                        .wrap(),
                )
                .children(status)
                .child(actions)
                .children(confirm_bar),
        );
    }
    card_el
}

// ── Add / edit form ──────────────────────────────────────────────────────────────────────

fn verification_line(kind: &str, theme: &PhoenixTheme) -> Option<rune::El> {
    let spec = phoenix_ai::providers::find(kind)?;
    let (label, color) = match spec.verification {
        Verification::Docs => (
            "Address and sign-in checked against the provider's documentation",
            theme.text_tertiary,
        ),
        Verification::Probe => (
            "The address answers, but the provider's documentation could not be read to confirm the details",
            caution(theme),
        ),
        Verification::Unverified => (
            "Not verified: depends on the server you point it at",
            caution(theme),
        ),
    };
    Some(note(label, color).key("set-ai-verified"))
}

pub fn form_card(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let form = &state.ai_form;
    let editing = form.editing.is_some();
    let mut card_el = card(theme).key("settings-ai-add").child(card_title(
        if editing {
            "Edit Provider"
        } else {
            "Add a Provider"
        },
        theme,
    ));
    if !editing {
        for group in [
            ProviderGroup::Hosted,
            ProviderGroup::Gateway,
            ProviderGroup::Cloud,
            ProviderGroup::Local,
            ProviderGroup::Custom,
        ] {
            let mut chips = row().w_full().flex_wrap().gap(ui::GAP_INLINE);
            for spec in REGISTRY.iter().filter(|p| p.group == group) {
                let id = spec.id;
                chips = chips.child(
                    chip(
                        format!("set-ai-preset-{id}"),
                        spec.name.to_string(),
                        form.kind == id,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| s.fill_ai_form_preset(id)),
                );
            }
            card_el = card_el
                .child(
                    text(group.label())
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(theme.text_tertiary),
                )
                .child(chips);
        }
    }
    let spec = phoenix_ai::providers::find(&form.kind);
    if let Some(spec) = spec {
        let caps = spec.caps;
        let mut can = vec!["chat"];
        for (on, name) in [
            (caps.vision, "vision"),
            (caps.tools, "tools"),
            (caps.embeddings, "embeddings"),
            (caps.streaming, "streaming"),
        ] {
            if on {
                can.push(name);
            }
        }
        let mut info = format!("Supports: {}.", can.join(", "));
        if !spec.note.is_empty() {
            info = format!("{} {info}", spec.note);
        }
        card_el = card_el.child(note(info, theme.text_secondary).key("set-ai-preset-note"));
        if let Some(line) = verification_line(spec.id, theme) {
            card_el = card_el.child(line);
        }
        if !spec.docs_url.is_empty() {
            card_el = card_el.child(note(
                format!("Docs: {}", spec.docs_url),
                theme.text_tertiary,
            ));
        }
    }
    card_el = card_el
        .child(form_field("Name", "set-ai-name", "My provider", &form.name, |s| &mut s.ai_form.name, theme))
        .child(form_field(
            "Base URL",
            "set-ai-url",
            "https://api.example.com/v1",
            &form.base_url,
            |s| &mut s.ai_form.base_url,
            theme,
        ))
        .child(password_field(
            "API key (saved in the system keychain)",
            "set-ai-key",
            &form.api_key,
            |s| &mut s.ai_form.api_key,
            theme,
        ))
        .child(note(
            if editing {
                "Leave blank to keep the saved key. A new key replaces it."
            } else {
                "Paste it here once: it is stored in the keychain, cleared from this box, and only its last four characters are ever shown."
            },
            theme.text_tertiary,
        ))
        .child(form_field(
            "Or read the key from an environment variable",
            "set-ai-env",
            "OPENAI_API_KEY (the variable's name, never the key)",
            &form.api_key_env,
            |s| &mut s.ai_form.api_key_env,
            theme,
        ))
        .child(form_field(
            "Models (comma separated; optional when the provider lists them)",
            "set-ai-models",
            "model-a, model-b",
            &form.models,
            |s| &mut s.ai_form.models,
            theme,
        ))
        .children(form.error.clone().map(|e| note(e, bad(theme)).key("set-ai-error")))
        .children(form.host_change.as_ref().map(|(_, new_host)| {
            small_button(
                "set-ai-move-key",
                format!("Use the saved key at {new_host}"),
                &assets::LOCK_OPEN,
                theme,
            )
            .on_press(|s: &mut DesktopState| s.use_saved_key_at_new_host())
        }));
    let mut buttons = row().gap(ui::GAP_INLINE).child(
        small_button(
            "set-ai-add",
            if editing {
                "Save changes"
            } else {
                "Add Provider"
            },
            if editing {
                &assets::CHECK
            } else {
                &assets::PLUS
            },
            theme,
        )
        .on_press(|s: &mut DesktopState| s.save_ai_provider_from_form()),
    );
    if editing {
        buttons = buttons.child(
            small_button("set-ai-edit-cancel", "Cancel", &assets::WIN_CLOSE, theme)
                .on_press(|s: &mut DesktopState| s.cancel_ai_provider_edit()),
        );
    }
    card_el.child(buttons)
}

// ── Task models ──────────────────────────────────────────────────────────────────────────

fn task_row(state: &DesktopState, task: AiTask, theme: &PhoenixTheme) -> rune::El {
    let pick = state.ai_task_pick(task);
    let pick_text = match pick.and_then(|r| state.ai_provider(&r.provider).map(|p| (p, r))) {
        Some((p, r)) => format!("{} · {}", p.name, r.model),
        None if task == AiTask::Embeddings => "Built-in (on this computer)".to_string(),
        None => "Not chosen".to_string(),
    };
    let open = state.ai_ui.task_open == Some(task);
    let mut controls = row().gap(ui::GAP_INLINE).child(
        small_button(
            format!("set-ai-task-{}", task.key()),
            if open { "Close" } else { "Change" },
            &assets::SLIDERS,
            theme,
        )
        .on_press(move |s: &mut DesktopState| s.toggle_ai_task_picker(task)),
    );
    if pick.is_some() {
        controls = controls.child(
            small_button(
                format!("set-ai-task-clear-{}", task.key()),
                "Clear",
                &assets::X_MARK,
                theme,
            )
            .on_press(move |s: &mut DesktopState| s.clear_ai_task_model(task)),
        );
    }
    let mut block = col().w_full().min_w(0.0).gap(8.0).child(
        row()
            .w_full()
            .min_w(0.0)
            .gap(16.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .shrink()
                    .gap(3.0)
                    .child(
                        text(task.label())
                            .font(TYPE_BODY_MEDIUM)
                            .color(theme.text_primary),
                    )
                    .child(
                        text(task.help())
                            .font(TYPE_META)
                            .color(theme.text_tertiary)
                            .w_full()
                            .wrap(),
                    )
                    .child(
                        text(pick_text)
                            .key(format!("set-ai-task-current-{}", task.key()))
                            .font(TYPE_META_MEDIUM)
                            .color(theme.text_secondary)
                            .w_full()
                            .wrap(),
                    ),
            )
            .child(controls),
    );
    if task == AiTask::Vision
        && let Some(host) = state.ai_vision_is_remote()
    {
        block = block.child(
            note(
                format!("Library images will be sent to {host} when this runs. Choose a model on this computer to keep them here."),
                caution(theme),
            )
            .key("set-ai-vision-warning"),
        );
    }
    if open {
        block = block.child(task_picker(state, task, theme));
    }
    block
}

fn task_picker(state: &DesktopState, task: AiTask, theme: &PhoenixTheme) -> rune::El {
    let providers = state.ai_task_providers(task);
    let mut panel = col()
        .key(format!("set-ai-picker-{}", task.key()))
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .padding(10.0)
        .radius(ui::RADIUS_SMALL)
        .fill(theme.sidebar)
        .border(1.0, theme.border);
    if providers.is_empty() {
        return panel.child(note(
            match task {
                AiTask::Embeddings => "None of your providers offers embeddings. Add OpenAI, Gemini, Mistral, OpenRouter, a local server or a custom endpoint.",
                AiTask::Vision => "None of your providers offers image input. Add one, or run a local vision model below.",
                AiTask::Chat => "Add a provider first.",
            },
            theme.text_tertiary,
        ));
    }
    let mut chips = row().w_full().flex_wrap().gap(ui::GAP_INLINE);
    let chosen = state.ai_ui.task_provider.clone();
    for p in &providers {
        let pid = p.id.clone();
        chips = chips.child(
            chip(
                format!("set-ai-task-provider-{}-{}", task.key(), p.id),
                p.name.clone(),
                chosen.as_deref() == Some(p.id.as_str()),
                theme,
            )
            .on_press(move |s: &mut DesktopState| s.ai_ui.task_provider = Some(pid.clone())),
        );
    }
    panel = panel.child(field_label("Provider", theme)).child(chips);
    let Some(provider_id) = chosen.filter(|c| providers.iter().any(|p| &p.id == c)) else {
        return panel;
    };
    let filter = state.ai_ui.task_filter.text.trim().to_ascii_lowercase();
    let models = state.ai_task_models(&provider_id, task);
    let matching: Vec<_> = models
        .iter()
        .filter(|m| filter.is_empty() || m.id.to_ascii_lowercase().contains(&filter))
        .collect();
    panel = panel.child(field_label("Model", theme)).child(text_field(
        "set-ai-task-filter",
        "Filter, or type a model id",
        &state.ai_ui.task_filter,
        |s| &mut s.ai_ui.task_filter,
        theme,
    ));
    if models.is_empty() {
        panel = panel.child(note(
            "No models listed for this account yet. Use Fetch models above, or type an id and press Use.",
            theme.text_tertiary,
        ));
    }
    const SHOWN: usize = 8;
    for m in matching.iter().take(SHOWN) {
        let (pid, mid) = (provider_id.clone(), m.id.clone());
        let mut label = m
            .name
            .clone()
            .filter(|n| n != &m.id)
            .map_or_else(|| m.id.clone(), |n| format!("{n}  ({})", m.id));
        if m.vision == Some(true) && task != AiTask::Embeddings {
            label.push_str("  · vision");
        }
        panel = panel.child(
            row()
                .key(format!("set-ai-task-model-{}-{}", task.key(), m.id))
                .w_full()
                .h(28.0)
                .px(10.0)
                .center_y()
                .radius(7.0)
                .role("button")
                .label(format!("Use {}", m.id))
                .focusable(true)
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .on_press(move |s: &mut DesktopState| s.set_ai_task_model(task, &pid, &mid))
                .child(
                    text(label)
                        .font(TYPE_META_MEDIUM)
                        .color(theme.text_primary)
                        .truncate(),
                ),
        );
    }
    if matching.len() > SHOWN {
        panel = panel.child(note(
            format!("{} more: type to narrow the list", matching.len() - SHOWN),
            theme.text_tertiary,
        ));
    }
    let typed = state.ai_ui.task_filter.text.trim().to_string();
    if !typed.is_empty() && !models.iter().any(|m| m.id == typed) {
        let pid = provider_id.clone();
        let t = typed.clone();
        panel = panel.child(
            small_button(
                "set-ai-task-use-typed",
                format!("Use \"{typed}\""),
                &assets::CHECK,
                theme,
            )
            .on_press(move |s: &mut DesktopState| s.set_ai_task_model(task, &pid, &t)),
        );
    }
    panel
}

pub fn tasks_card(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let mut card_el = card(theme)
        .key("settings-ai-defaults")
        .child(card_title("Models for Each Task", theme))
        .child(note(
            "Chat answers in the sidebar assistant (with none picked it stays on this computer). Vision writes image descriptions from the inspector. Local stays the default: library images go only to the account chosen for vision, after you confirm when it is not this computer.",
            theme.text_tertiary,
        ));
    for (i, task) in AiTask::ACTIVE.into_iter().enumerate() {
        if i > 0 {
            card_el = card_el.child(divider(theme));
        }
        card_el = card_el.child(task_row(state, task, theme));
    }
    card_el.child(
        text(format!(
            "Assistant endpoint: {} at {}",
            state.prefs.llm_model, state.prefs.llm_endpoint_url
        ))
        .key("set-ai-current")
        .font(TYPE_MICRO)
        .color(theme.text_secondary)
        .w_full()
        .wrap(),
    )
}

// ── Local models ─────────────────────────────────────────────────────────────────────────

fn runtime_row(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let own = state.prefs.ai_models.local.server_path.trim().to_string();
    let plan = state.ai_runtime_plan();
    let known = state.ai_disk_known();
    let installed = state.ai_server_binary();
    let rt = state.ai_rt.lock().runtime.clone();
    let err = state.ai_rt.lock().runtime_error.clone();
    let mut block = col().key("set-ai-runtime").w_full().min_w(0.0).gap(8.0);
    let title = match (&plan, own.is_empty()) {
        (_, false) => "llama.cpp runtime: your own llama-server".to_string(),
        (Some(p), true) => format!(
            "llama.cpp runtime {} ({})",
            phoenix_ai::llama_runtime::PINNED_TAG,
            p.backend.label()
        ),
        (None, true) => "llama.cpp runtime".to_string(),
    };
    let detail = if !known {
        "Checking the runtime folder…".to_string()
    } else if !own.is_empty() {
        own.clone()
    } else if installed.is_some() {
        "Installed. Models you run here use it.".to_string()
    } else if let Some(p) = &plan {
        format!(
            "Not installed. Suzaku downloads llama.cpp's own build ({}), verifies its integrity and unpacks it into its data folder.",
            human_bytes(p.download_bytes())
        )
    } else {
        "There is no prebuilt llama.cpp for this computer: point at your own llama-server."
            .to_string()
    };
    block = block.child(
        row()
            .w_full()
            .min_w(0.0)
            .gap(16.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .shrink()
                    .gap(3.0)
                    .child(
                        text(title)
                            .font(TYPE_BODY_MEDIUM)
                            .color(theme.text_primary)
                            .w_full()
                            .wrap(),
                    )
                    .child(
                        text(detail)
                            .font(TYPE_META)
                            .color(theme.text_tertiary)
                            .w_full()
                            .wrap(),
                    ),
            )
            .child(
                match (&rt, installed.is_some() || !own.is_empty() || !known) {
                    (Some(entry), _) => {
                        let mut r = row().gap(ui::GAP_INLINE);
                        if entry.phase == DlPhase::Running && !entry.control.is_verifying() {
                            r = r.child(
                                small_button(
                                    "set-ai-runtime-pause",
                                    "Pause",
                                    &assets::PAUSE_FILLED,
                                    theme,
                                )
                                .on_press(|s: &mut DesktopState| s.pause_ai_runtime()),
                            );
                        } else if entry.phase != DlPhase::Running {
                            r = r.child(
                                small_button(
                                    "set-ai-runtime-resume",
                                    "Resume",
                                    &assets::PLAY_FILLED,
                                    theme,
                                )
                                .on_press(|s: &mut DesktopState| s.install_ai_runtime()),
                            );
                        }
                        r.child(
                            small_button("set-ai-runtime-cancel", "Cancel", &assets::X_MARK, theme)
                                .on_press(|s: &mut DesktopState| s.cancel_ai_runtime()),
                        )
                    }
                    (None, true) => row(),
                    (None, false) => row().child(
                        small_button(
                            "set-ai-runtime-install",
                            "Install runtime",
                            &assets::FOLDER_DOWNLOAD,
                            theme,
                        )
                        .on_press(|s: &mut DesktopState| s.install_ai_runtime()),
                    ),
                },
            ),
    );
    if let Some(entry) = rt {
        block = block
            .child(progress_bar(entry.fraction(), theme))
            .child(note(
                match &entry.phase {
                    DlPhase::Running if entry.control.is_verifying() => "Verifying…".to_string(),
                    DlPhase::Running => format!(
                        "{} of {}",
                        human_bytes(entry.downloaded()),
                        human_bytes(entry.bytes_total)
                    ),
                    DlPhase::Paused => format!("Paused at {}", human_bytes(entry.downloaded())),
                    DlPhase::Failed(e) => e.clone(),
                },
                theme.text_tertiary,
            ));
    }
    if let Some(e) = err {
        block = block.child(note(e, bad(theme)).key("set-ai-runtime-error"));
    }
    let backend = state.ai_backend();
    block = block.child(
        row()
            .w_full()
            .flex_wrap()
            .gap(ui::GAP_INLINE)
            .center_y()
            .child(
                text("GPU backend")
                    .font(TYPE_META)
                    .color(theme.text_secondary),
            )
            .child(segmented_control(
                "set-ai-backend",
                backend,
                &[
                    ("Auto", Backend::Auto),
                    ("CPU", Backend::Cpu),
                    ("Vulkan", Backend::Vulkan),
                    ("CUDA", Backend::Cuda),
                ],
                theme,
                |s: &mut DesktopState, b| s.set_ai_backend(b),
            ))
            .child(
                small_button(
                    "set-ai-own-server",
                    "Use my own llama-server…",
                    &assets::FOLDER_OPEN,
                    theme,
                )
                .on_press_tx(|_s: &mut DesktopState, tx: &mut Tx| {
                    tx.open_files(
                        rune::FileDialogOptions {
                            title: "Choose llama-server".to_string(),
                            ..rune::FileDialogOptions::default()
                        },
                        |s: &mut DesktopState, result, _tx| {
                            let Ok(Some(paths)) = result else { return };
                            let Some(path) = paths.first() else { return };
                            s.prefs.ai_models.local.server_path =
                                path.to_string_lossy().into_owned();
                            s.save_prefs();
                            s.refresh_ai_disk();
                        },
                    );
                }),
            )
            .children((!own.is_empty()).then(|| {
                small_button(
                    "set-ai-managed-server",
                    "Use the managed runtime",
                    &assets::REFRESH,
                    theme,
                )
                .on_press(|s: &mut DesktopState| {
                    s.prefs.ai_models.local.server_path.clear();
                    s.save_prefs();
                    s.refresh_ai_disk();
                })
            })),
    );
    block.child(note(
        "Auto uses Vulkan on Windows and Linux (any recent NVIDIA, AMD or Intel GPU) and Metal on a Mac. CUDA is fastest on NVIDIA and needs a current driver (an extra download). CPU works everywhere, slowly.",
        theme.text_tertiary,
    ))
}

pub(crate) fn folder_row(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let dir = state.ai_models_dir();
    let custom = !state.prefs.ai_models.local.models_dir.trim().is_empty();
    let shown = dir.map_or_else(|| "Not available".to_string(), |d| d.display().to_string());
    let mut buttons = row().gap(ui::GAP_INLINE).child(
        small_button("set-ai-models-dir", "Change…", &assets::FOLDER_OPEN, theme).on_press_tx(
            |_s: &mut DesktopState, tx: &mut Tx| {
                tx.open_folder(
                    rune::FileDialogOptions {
                        title: "Choose the models folder".to_string(),
                        ..rune::FileDialogOptions::default()
                    },
                    |s: &mut DesktopState, result, _tx| {
                        if let Ok(Some(path)) = result
                            && let Err(e) = s.set_ai_models_dir(&path)
                        {
                            s.status_toast_filter = None;
                            s.status_toast = Some(e);
                        }
                    },
                );
            },
        ),
    );
    if custom {
        buttons = buttons.child(
            small_button(
                "set-ai-models-dir-reset",
                "Use default",
                &assets::REFRESH,
                theme,
            )
            .on_press(|s: &mut DesktopState| s.reset_ai_models_dir()),
        );
    }
    setting_row("Models folder", &shown, buttons, theme)
}

fn server_status(state: &DesktopState, theme: &PhoenixTheme) -> Option<rune::El> {
    let phase = state.ai_rt.lock().server_phase.clone();
    Some(match phase {
        ServerPhase::Idle => return None,
        ServerPhase::Starting(label) => note(
            format!("Loading {label}… this can take a minute for a large model."),
            theme.text_secondary,
        ),
        ServerPhase::Running { label, url } => row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(
                text(format!("Running {label} at {url}"))
                    .key("set-ai-server-running")
                    .font(TYPE_META)
                    .color(good(theme))
                    .grow(1.0)
                    .min_w(0.0)
                    .wrap(),
            )
            .child(
                small_button("set-ai-server-stop", "Stop", &assets::PAUSE_FILLED, theme)
                    .on_press(|s: &mut DesktopState| s.stop_ai_server()),
            ),
        ServerPhase::Failed(e) => note(format!("The local server did not start: {e}"), bad(theme))
            .key("set-ai-server-failed"),
    })
}

fn catalog_row(
    state: &DesktopState,
    m: &'static phoenix_ai::local_models::CatalogModel,
    theme: &PhoenixTheme,
) -> rune::El {
    let (entry, phase, confirming_delete, confirming_discard) = {
        let shared = state.ai_rt.lock();
        (
            shared.downloads.get(m.id).cloned(),
            shared.server_phase.clone(),
            shared.pending_delete_model.as_deref() == Some(m.id),
            shared.pending_discard_download.as_deref() == Some(m.id),
        )
    };
    let known = state.ai_disk_known();
    let installed = state.ai_model_installed(m.id);
    let running = matches!(&phase, ServerPhase::Running { label, .. } if label == m.name);
    // Loading counts: Stop must be there while the model loads.
    let loading = matches!(&phase, ServerPhase::Starting(label) if label == m.name);
    let (id1, id2, id3, id4) = (
        m.id.to_string(),
        m.id.to_string(),
        m.id.to_string(),
        m.id.to_string(),
    );
    let mut actions = row().gap(ui::GAP_INLINE);
    let mut progress: Option<rune::El> = None;
    match &entry {
        Some(e) => {
            let verifying = e.control.is_verifying();
            progress = Some(
                col()
                    .w_full()
                    .gap(4.0)
                    .child(progress_bar(e.fraction(), theme))
                    .child(note(
                        match &e.phase {
                            DlPhase::Running if verifying => "Verifying download…".to_string(),
                            DlPhase::Running => {
                                let mut line = format!(
                                    "{} of {}",
                                    human_bytes(e.downloaded()),
                                    human_bytes(e.bytes_total),
                                );
                                let rate = e.rate_bps();
                                if rate > 1.0 {
                                    line.push_str(&format!(" · {}/s", human_bytes(rate as u64)));
                                }
                                if let Some(eta) = e.eta_secs() {
                                    line.push_str(&format!(
                                        " · about {} left",
                                        crate::plugin_jobs::format_duration(eta)
                                    ));
                                }
                                if e.file_count > 1 {
                                    line.push_str(&format!(
                                        " (file {} of {})",
                                        e.file_index, e.file_count
                                    ));
                                }
                                line
                            }
                            DlPhase::Paused => format!("Paused at {}", human_bytes(e.downloaded())),
                            DlPhase::Failed(msg) => msg.clone(),
                        },
                        if matches!(e.phase, DlPhase::Failed(_)) {
                            bad(theme)
                        } else {
                            theme.text_tertiary
                        },
                    )),
            );
            match &e.phase {
                DlPhase::Running if !verifying => {
                    actions = actions.child(
                        small_button(
                            format!("set-ai-dl-pause-{}", m.id),
                            "Pause",
                            &assets::PAUSE_FILLED,
                            theme,
                        )
                        .on_press(move |s: &mut DesktopState| s.pause_ai_download(&id1)),
                    );
                }
                DlPhase::Running => {}
                DlPhase::Paused => {
                    actions = actions.child(
                        small_button(
                            format!("set-ai-dl-resume-{}", m.id),
                            "Resume",
                            &assets::PLAY_FILLED,
                            theme,
                        )
                        .on_press(move |s: &mut DesktopState| s.start_ai_download(&id1)),
                    );
                }
                DlPhase::Failed(_) => {
                    actions = actions.child(
                        small_button(
                            format!("set-ai-dl-retry-{}", m.id),
                            "Retry",
                            &assets::REFRESH,
                            theme,
                        )
                        .on_press(move |s: &mut DesktopState| s.start_ai_download(&id1)),
                    );
                }
            }
            if confirming_discard {
                actions = actions
                    .child(
                        small_button(
                            format!("set-ai-dl-discard-confirm-{}", m.id),
                            "Discard partial",
                            &assets::TRASH,
                            theme,
                        )
                        .on_press(move |s: &mut DesktopState| s.cancel_ai_download(&id2)),
                    )
                    .child(
                        small_button(
                            format!("set-ai-dl-discard-keep-{}", m.id),
                            "Keep",
                            &assets::X_MARK,
                            theme,
                        )
                        .on_press(|s: &mut DesktopState| s.cancel_discard_ai_download()),
                    );
            } else {
                actions = actions.child(
                    small_button(
                        format!("set-ai-dl-cancel-{}", m.id),
                        "Discard…",
                        &assets::X_MARK,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| s.request_discard_ai_download(&id2)),
                );
            }
        }
        None if !known => {
            actions = actions.child(
                text("Checking the models folder…")
                    .font(TYPE_MICRO)
                    .color(theme.text_tertiary),
            );
        }
        None if installed => {
            actions = actions.child(if running || loading {
                small_button(
                    format!("set-ai-stop-{}", m.id),
                    "Stop",
                    &assets::PAUSE_FILLED,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.stop_ai_server())
            } else {
                small_button(
                    format!("set-ai-run-{}", m.id),
                    "Run",
                    &assets::PLAY_FILLED,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| {
                    s.run_ai_local_model(LocalSelection::Catalog(id3.clone()))
                })
            });
            if confirming_delete {
                actions = actions
                    .child(
                        small_button(
                            format!("set-ai-delete-confirm-{}", m.id),
                            "Confirm delete",
                            &assets::TRASH,
                            theme,
                        )
                        .on_press(move |s: &mut DesktopState| s.delete_ai_model(&id4)),
                    )
                    .child(
                        small_button(
                            format!("set-ai-delete-cancel-{}", m.id),
                            "Keep",
                            &assets::X_MARK,
                            theme,
                        )
                        .on_press(|s: &mut DesktopState| s.cancel_delete_ai_model()),
                    );
            } else {
                actions = actions.child(
                    small_button(
                        format!("set-ai-delete-{}", m.id),
                        "Delete…",
                        &assets::TRASH,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| s.request_delete_ai_model(&id4)),
                );
            }
        }
        None => {
            actions = actions.child(
                small_button(
                    format!("set-ai-download-{}", m.id),
                    format!("Download ({})", human_bytes(m.download_bytes())),
                    &assets::FOLDER_DOWNLOAD,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| s.start_ai_download(&id1)),
            );
        }
    }
    col()
        .key(format!("set-ai-catalog-{}", m.id))
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .child(
                    text(m.name)
                        .font(TYPE_BODY_MEDIUM)
                        .color(theme.text_primary)
                        .truncate(),
                )
                .child(badge(
                    if m.kind == LocalKind::Vision {
                        "Vision"
                    } else {
                        "Text"
                    },
                    theme,
                ))
                .children(installed.then(|| badge("Downloaded", theme)))
                .children(running.then(|| badge("Running", theme)))
                .children(loading.then(|| badge("Loading…", theme))),
        )
        .child(
            text(format!("{} {}", m.note, catalog_summary(m)))
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        )
        .children(progress)
        .child(actions)
}

pub fn local_models_card(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let mut card_el = card(theme)
        .key("settings-ai-local")
        .child(card_title("Local Models", theme))
        .child(note(
            "Run a model on this computer with llama.cpp. Nothing leaves it. Downloads come from Hugging Face, resume after a pause or a dropped connection, and are verified for integrity before they are kept.",
            theme.text_tertiary,
        ))
        .child(folder_row(state, theme))
        .child(divider(theme))
        .child(runtime_row(state, theme))
        .children(server_status(state, theme));
    for m in CATALOG {
        card_el = card_el
            .child(divider(theme))
            .child(catalog_row(state, m, theme));
    }
    card_el
}

/// On-device native OS OCR indexing controls, progress indicator, recovery actions,
/// Linux Tesseract language selector, and setup hint.
pub fn ocr_card(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let status = state.ocr_backfill_status();
    let up_to_date = status.indexed >= status.total_eligible
        && status.pending == 0
        && status.in_flight == 0
        && !status.paused
        && !status.running;
    let needs_pause_control = status.paused
        || status.running
        || status.pending > 0
        || status.in_flight > 0
        || status.indexed < status.total_eligible;

    let progress_text = if !status.probed {
        "Engine: Checking…".to_string()
    } else if !status.available {
        format!("Engine: {}", status.engine_label)
    } else if status.total_eligible == 0 {
        format!("Engine: {} · No still images to index", status.engine_label)
    } else {
        let state_word = if !status.enabled {
            "Disabled"
        } else if status.paused {
            "Paused"
        } else if status.running {
            "Indexing…"
        } else if up_to_date {
            "Up to date"
        } else {
            "Idle"
        };
        format!(
            "Engine: {} · {}/{} images indexed ({} with text) · {}",
            status.engine_label,
            status.indexed,
            status.total_eligible,
            status.with_text,
            state_word
        )
    };

    let progress_control = if state.is_read_only() {
        badge("Read-only", theme)
    } else if !status.probed {
        badge("Checking…", theme).key("set-ai-ocr-checking")
    } else if !status.available {
        badge("Unavailable", theme)
    } else if !status.enabled {
        badge("Off", theme)
    } else if needs_pause_control {
        let (label, glyph) = if status.paused {
            ("Resume", &assets::PLAY_FILLED)
        } else {
            ("Pause", &assets::PAUSE_FILLED)
        };
        small_button("set-ai-ocr-pause-resume", label, glyph, theme)
            .on_press(|s: &mut DesktopState| s.toggle_ocr_paused())
    } else {
        badge("Up to date", theme).key("set-ai-ocr-up-to-date")
    };

    let mut card_el = card(theme)
        .key("settings-ai-ocr")
        .child(card_title("Image Text (OCR)", theme))
        .child(note(
            "Extracts visible text from screenshots and still images locally on this device so they appear in search. Image data never leaves your computer.",
            theme.text_tertiary,
        ))
        .child(setting_row(
            "Automatic OCR indexing",
            "Index visible text in the background using the native OS OCR engine.",
            crate::settings::toggle_switch(
                "set-ai-ocr-enabled",
                "Automatic OCR indexing",
                status.enabled,
                theme,
                |s: &mut DesktopState| {
                    let next = !s.prefs.ai_models.ocr.enabled;
                    s.set_ocr_enabled(next);
                },
            ),
            theme,
        ))
        .child(divider(theme))
        .child(setting_row(
            "Backfill progress",
            &progress_text,
            progress_control,
            theme,
        ));

    if status.available && status.total_eligible > 0 {
        let fraction =
            (status.indexed.min(status.total_eligible) as f32) / (status.total_eligible as f32);
        card_el = card_el.child(progress_bar(fraction, theme).key("set-ai-ocr-progress"));
    }

    if status.failed > 0 {
        card_el = card_el.child(
            note(
                format!(
                    "{} {} failed OCR indexing and will not retry automatically.",
                    status.failed,
                    if status.failed == 1 {
                        "image"
                    } else {
                        "images"
                    }
                ),
                caution(theme),
            )
            .key("set-ai-ocr-failed"),
        );
    }

    if status.available && !state.is_read_only() && !state.is_locked() {
        let mut actions = row()
            .key("set-ai-ocr-actions")
            .w_full()
            .flex_wrap()
            .gap(ui::GAP_INLINE);

        if status.failed > 0 {
            actions = actions.child(
                small_button(
                    "set-ai-ocr-retry-failed",
                    format!("Retry failed ({})", status.failed),
                    &assets::REFRESH,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.retry_failed_ocr()),
            );
        }

        if state.ai_ui.ocr_reindex_confirm {
            actions = actions
                .child(
                    small_button(
                        "set-ai-ocr-reindex-confirm",
                        "Confirm re-index",
                        &assets::REFRESH,
                        theme,
                    )
                    .on_press(|s: &mut DesktopState| s.confirm_reindex_ocr()),
                )
                .child(
                    small_button(
                        "set-ai-ocr-reindex-cancel",
                        "Cancel",
                        &assets::X_MARK,
                        theme,
                    )
                    .on_press(|s: &mut DesktopState| s.cancel_reindex_ocr()),
                );
            card_el = card_el
                .child(
                    note(
                        "Clear cached OCR text for all images in this library and start a fresh background scan?",
                        caution(theme),
                    )
                    .key("set-ai-ocr-reindex-warning"),
                )
                .child(actions);
        } else {
            actions = actions.child(
                small_button(
                    "set-ai-ocr-reindex",
                    "Re-index library…",
                    &assets::REFRESH,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.request_reindex_ocr()),
            );
            card_el = card_el.child(actions);
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    if let Some(ref lang_info) = status.languages
        && (!lang_info.installed.is_empty() || !lang_info.missing.is_empty())
    {
        let active_summary = if lang_info.active.is_empty() {
            "None".to_string()
        } else if lang_info.auto_mode {
            format!("Auto ({})", lang_info.active.join("+"))
        } else {
            format!("Custom ({})", lang_info.active.join("+"))
        };
        let is_auto_pref = state.prefs.ai_models.ocr.languages.is_empty();
        let mut lang_chips = row()
            .key("set-ai-ocr-languages")
            .w_full()
            .flex_wrap()
            .gap(ui::GAP_INLINE)
            .child(
                chip(
                    "set-ai-ocr-lang-auto".to_string(),
                    "Auto".to_string(),
                    is_auto_pref,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.set_ocr_languages(Vec::new())),
            );
        for code in &lang_info.installed {
            let selected = state
                .prefs
                .ai_models
                .ocr
                .languages
                .iter()
                .any(|c| c == code);
            let code_owned = code.clone();
            lang_chips = lang_chips.child(
                chip(
                    format!("set-ai-ocr-lang-{code}"),
                    code.clone(),
                    selected,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| s.toggle_ocr_language(&code_owned)),
            );
        }
        for code in &lang_info.missing {
            let code_owned = code.clone();
            lang_chips = lang_chips.child(
                chip(
                    format!("set-ai-ocr-lang-missing-{code}"),
                    format!("{code} (missing)"),
                    true,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| s.toggle_ocr_language(&code_owned)),
            );
        }

        card_el = card_el
            .child(divider(theme))
            .child(
                col()
                    .w_full()
                    .gap(6.0)
                    .child(
                        row()
                            .w_full()
                            .center_y()
                            .gap(ui::GAP_INLINE)
                            .child(
                                text("OCR languages (Tesseract)")
                                    .font(TYPE_BODY_MEDIUM)
                                    .color(theme.text_primary),
                            )
                            .child(el().grow(1.0))
                            .child(
                                badge(active_summary, theme).key("set-ai-ocr-lang-active"),
                            ),
                    )
                    .child(note(
                        "Auto detects installed Tesseract packs for your locale and English (up to 4 packs). Select specific packs to narrow recognition, then use Re-index library to rescan existing images.",
                        theme.text_tertiary,
                    ))
                    .child(lang_chips),
            );

        if !lang_info.missing.is_empty() {
            let fallback_note = if lang_info.auto_mode {
                "Falling back to automatic detection."
            } else {
                "Using remaining installed packs."
            };
            card_el = card_el.child(
                note(
                    format!(
                        "Selected Tesseract language pack(s) not installed: {}. {}",
                        lang_info.missing.join(", "),
                        fallback_note
                    ),
                    caution(theme),
                )
                .key("set-ai-ocr-lang-missing"),
            );
        }
    }

    if let Some(hint) = status.setup_hint {
        card_el = card_el
            .child(divider(theme))
            .child(note(hint, theme.text_secondary).key("set-ai-ocr-setup-hint"));
    }
    card_el
}

fn custom_model_card(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let ui_state = &state.ai_ui;
    let file_name = |p: &std::path::Path| {
        p.file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    };
    let model_label = ui_state
        .pending_model
        .as_deref()
        .map_or("No file chosen".to_string(), file_name);
    let proj_label = ui_state
        .pending_mmproj
        .as_deref()
        .map_or("None (text only)".to_string(), file_name);
    let mut card_el = card(theme)
        .key("settings-ai-custom")
        .child(card_title("Use a Model File", theme))
        .child(note(
            "Point at a .gguf you already have, anywhere on disk. A vision model also needs its mmproj file. The file is read in place: nothing is copied.",
            theme.text_tertiary,
        ))
        .child(setting_row(
            "Model (.gguf)",
            &model_label,
            small_button("set-ai-pick-model", "Choose…", &assets::FOLDER_OPEN, theme).on_press_tx(|_s: &mut DesktopState, tx: &mut Tx| {
                tx.open_files(
                    rune::FileDialogOptions { title: "Choose a GGUF model".to_string(), ..rune::FileDialogOptions::default() }.filter("GGUF model", &["gguf"]),
                    |s: &mut DesktopState, result, _tx| {
                        let Ok(Some(paths)) = result else { return };
                        let Some(path) = paths.first() else { return };
                        s.ai_ui.custom_error = None;
                        s.ai_ui.pending_model = Some(path.clone());
                    },
                );
            }),
            theme,
        ))
        .child(setting_row(
            "Vision file (mmproj, optional)",
            &proj_label,
            small_button("set-ai-pick-mmproj", "Choose…", &assets::FOLDER_OPEN, theme).on_press_tx(|_s: &mut DesktopState, tx: &mut Tx| {
                tx.open_files(
                    rune::FileDialogOptions { title: "Choose the mmproj file".to_string(), ..rune::FileDialogOptions::default() }.filter("GGUF projector", &["gguf"]),
                    |s: &mut DesktopState, result, _tx| {
                        let Ok(Some(paths)) = result else { return };
                        s.ai_ui.pending_mmproj = paths.first().cloned();
                    },
                );
            }),
            theme,
        ))
        .children(ui_state.custom_error.clone().map(|e| note(e, bad(theme)).key("set-ai-custom-error")));
    if ui_state.pending_model.is_some() {
        card_el = card_el.child(row().child(
            small_button("set-ai-add-model", "Add model", &assets::PLUS, theme).on_press(
                |s: &mut DesktopState| {
                    let (Some(model), mmproj) = (
                        s.ai_ui.pending_model.clone(),
                        s.ai_ui.pending_mmproj.clone(),
                    ) else {
                        return;
                    };
                    s.add_custom_ai_model(&model, mmproj.as_deref());
                },
            ),
        ));
    }
    for (index, c) in state.prefs.ai_models.local.custom.iter().enumerate() {
        let running = matches!(&state.ai_rt.lock().server_phase, ServerPhase::Running { label, .. } if label == &c.name);
        let stopping_server = state.ai_running_selection() == Some(LocalSelection::Custom(index));
        let vision = !c.mmproj_path.is_empty();
        let confirming_remove =
            state.ai_ui.pending_delete == Some(AiPendingDelete::CustomModel(index));
        card_el = card_el.child(divider(theme)).child(
            row()
                .key(format!("set-ai-custom-{index}"))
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
                        .child(
                            text(c.name.clone())
                                .font(TYPE_BODY_MEDIUM)
                                .color(theme.text_primary)
                                .truncate(),
                        )
                        .child(
                            text(c.model_path.clone())
                                .font(TYPE_MICRO)
                                .color(theme.text_tertiary)
                                .w_full()
                                .wrap(),
                        ),
                )
                .child(badge(if vision { "Vision" } else { "Text" }, theme))
                .child(if running {
                    small_button(
                        format!("set-ai-custom-stop-{index}"),
                        "Stop",
                        &assets::PAUSE_FILLED,
                        theme,
                    )
                    .on_press(|s: &mut DesktopState| s.stop_ai_server())
                } else {
                    small_button(
                        format!("set-ai-custom-run-{index}"),
                        "Run",
                        &assets::PLAY_FILLED,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| {
                        s.run_ai_local_model(LocalSelection::Custom(index))
                    })
                })
                .child(
                    el().key(format!("set-ai-custom-remove-{index}"))
                        .size(26.0, 26.0)
                        .radius(ui::RADIUS_SMALL)
                        .center()
                        .role("button")
                        .label(format!("Remove {}", c.name))
                        .focusable(true)
                        .hover_fill(theme.hover)
                        .on_press(move |s: &mut DesktopState| {
                            s.request_remove_custom_ai_model(index)
                        })
                        .child(icon(&assets::X_MARK, 12.0).color(theme.text_secondary)),
                ),
        );
        if confirming_remove {
            let message = if stopping_server {
                format!(
                    "Remove {}? Confirming will stop its running local server before removing the entry. The file on disk is not deleted.",
                    c.name
                )
            } else {
                format!(
                    "Remove {} from this list? The file on disk is not deleted.",
                    c.name
                )
            };
            card_el = card_el.child(delete_confirm_bar(
                format!("set-ai-custom-remove-confirm-bar-{index}"),
                message,
                format!("set-ai-custom-remove-confirm-{index}"),
                "Confirm remove",
                format!("set-ai-custom-remove-cancel-{index}"),
                move |s: &mut DesktopState| s.confirm_remove_custom_ai_model(index),
                theme,
            ));
        }
    }
    card_el
}

fn detect_card(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    let (detecting, detected) = {
        let shared = state.ai_rt.lock();
        (shared.detecting, shared.detected.clone())
    };
    let mut card_el = card(theme)
        .key("settings-ai-detect")
        .child(card_title("Servers on This Computer", theme))
        .child(setting_row(
            "Detect running servers",
            "Looks for Ollama, LM Studio, llama.cpp and vLLM on their usual local addresses. Only when you ask.",
            small_button(
                "set-ai-detect",
                if detecting { "Looking…" } else { "Detect" },
                &assets::LOUPE_MAGNIFIER,
                theme,
            )
            .on_press(|s: &mut DesktopState| s.detect_ai_servers()),
            theme,
        ));
    match detected {
        None => {}
        Some(found) if found.is_empty() => {
            card_el = card_el.child(
                note(
                    "Nothing found. Start Ollama or LM Studio, then try again.",
                    theme.text_tertiary,
                )
                .key("set-ai-detect-none"),
            );
        }
        Some(found) => {
            for server in found {
                let kind = server.provider_id;
                let added = state
                    .prefs
                    .ai_models
                    .providers
                    .iter()
                    .any(|p| p.kind == kind && p.base_url == server.base_url);
                let names: Vec<String> =
                    server.models.iter().take(4).map(|m| m.id.clone()).collect();
                card_el = card_el.child(divider(theme)).child(
                    row()
                        .key(format!("set-ai-detected-{kind}"))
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
                                    text(server.name)
                                        .font(TYPE_BODY_MEDIUM)
                                        .color(theme.text_primary),
                                )
                                .child(
                                    text(format!(
                                        "{} · {} model(s){}",
                                        server.base_url,
                                        server.models.len(),
                                        if names.is_empty() {
                                            String::new()
                                        } else {
                                            format!(": {}", names.join(", "))
                                        }
                                    ))
                                    .font(TYPE_MICRO)
                                    .color(theme.text_tertiary)
                                    .w_full()
                                    .wrap(),
                                ),
                        )
                        .child(if added {
                            badge("Added", theme)
                        } else {
                            small_button(
                                format!("set-ai-detected-add-{kind}"),
                                "Add as provider",
                                &assets::PLUS,
                                theme,
                            )
                            .on_press(move |s: &mut DesktopState| s.add_detected_ai_server(kind))
                        }),
                );
            }
        }
    }
    card_el
}

/// The section switcher at the top of the tab.
pub fn section_switcher(state: &DesktopState, theme: &PhoenixTheme) -> rune::El {
    use crate::ai_settings::AiSection;
    row().w_full().child(segmented_control(
        "set-ai-section",
        state.ai_ui.section,
        &[
            ("Providers", AiSection::Providers),
            ("Task models", AiSection::Tasks),
            ("Local", AiSection::Local),
            ("Files & servers", AiSection::Files),
            ("Config", AiSection::Config),
        ],
        theme,
        |s: &mut DesktopState, section| s.set_ai_section(section),
    ))
}

pub fn files_cards(state: &DesktopState, theme: &PhoenixTheme) -> Vec<rune::El> {
    vec![custom_model_card(state, theme), detect_card(state, theme)]
}
