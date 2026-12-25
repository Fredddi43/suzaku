use crate::assets;
use crate::command_palette::{modal_button, modal_header, modal_panel, modal_scrim};
use crate::settings::{small_button, toggle_switch};
use crate::state::DesktopState;
use crate::theme::{
    self as ui, PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_META, TYPE_META_MEDIUM, TYPE_MICRO_TABULAR,
};
use rune::{El, ScrollSpec, SurfaceFit, col, el, icon, row, text};

use super::{ItemRow, Phase, Source};

fn note(msg: impl Into<String>, color: rune::Color) -> El {
    text(msg.into())
        .font(TYPE_META)
        .color(color)
        .w_full()
        .wrap()
}

pub(crate) fn dialog(state: &DesktopState, theme: &PhoenixTheme, window: (f32, f32)) -> El {
    let Some(review) = &state.tag_review else {
        return el();
    };
    let (title, explanation) = match review.source {
        Source::Prompt => (
            "Review prompt tags",
            "These words come from the positive image-generation prompt. They may describe things missing from the picture. Deselect any you don’t want.",
        ),
        Source::Image => (
            "Review image tags",
            "WD3 predicted these tags from the original images on this computer. Deselect any incorrect guesses.",
        ),
    };
    let width = (window.0 - 32.0).clamp(320.0, 680.0);
    let mut panel =
        modal_panel("dialog-panel", width, theme, DesktopState::close_dialog).child(modal_header(
            "dialog-header",
            "dialog-close",
            &assets::SPARKLE,
            title,
            theme,
            DesktopState::close_dialog,
        ));
    let mut intro = col()
        .key("review-intro")
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(8.0)
        .child(note(explanation, theme.text_secondary));
    let mut bottom = row()
        .key("review-footer")
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(8.0)
        .center_y()
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border);
    let more = review.end() < review.ids.len();
    let page = format!(
        "Items {}–{} of {}",
        review.offset + 1,
        review.end(),
        review.ids.len()
    );
    if let Some(message) = &review.error {
        intro = intro.child(note(message, theme.destructive).key("review-error"));
    }
    match review.phase {
        Phase::Scanning(i) => {
            let status = if i == 0 && review.source == Source::Image {
                "Loading WD3 and checking the first image…".to_string()
            } else {
                format!(
                    "Checking item {} of {}…",
                    review.offset + i + 1,
                    review.ids.len()
                )
            };
            intro = intro.child(note(status, theme.text_primary).key("review-progress"));
        }
        Phase::Saving => {
            intro = intro.child(note("Saving the selected tags…", theme.text_primary));
        }
        Phase::Failed => {}
        Phase::Ready => {
            let chosen = review
                .rows
                .iter()
                .flat_map(|r| &r.tags)
                .filter(|t| t.checked)
                .count();
            let count = review
                .rows
                .iter()
                .filter(|r| r.tags.iter().any(|t| t.checked))
                .count();
            let summary = format!(
                "{chosen} selected on {count} {}",
                if count == 1 { "item" } else { "items" }
            );
            let mut heading = row().w_full().center_y().gap(10.0);
            if review.ids.len() > 1 {
                heading =
                    heading.child(text(page).font(TYPE_META_MEDIUM).color(theme.text_primary));
            }
            heading = heading
                .child(
                    text(summary)
                        .font(TYPE_META)
                        .color(theme.text_secondary)
                        .min_w(0.0)
                        .shrink()
                        .truncate(),
                )
                .child(el().grow(1.0));
            if review.rows.iter().any(|r| !r.tags.is_empty()) {
                let select = chosen == 0;
                heading = heading.child(
                    small_button(
                        "review-toggle-all",
                        if select { "Select page" } else { "Clear page" },
                        &assets::CHECK,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| {
                        if let Some(review) = &mut s.tag_review {
                            for choice in review.rows.iter_mut().flat_map(|r| &mut r.tags) {
                                choice.checked = select;
                            }
                        }
                    }),
                );
            }
            intro = intro.child(heading);
            let busy = state.actions.running || state.actions.worker_in_flight;
            if busy || state.is_read_only() {
                intro = intro.child(note(
                    if busy {
                        "Wait for the current action to finish before saving."
                    } else {
                        "Read-only mode is on."
                    },
                    theme.text_secondary,
                ));
            }
            let mut list = col()
                .key(format!("review-page-{}", review.offset))
                .w_full()
                .px(16.0)
                .pb(12.0)
                .gap(10.0)
                .max_h((window.1 - 276.0).clamp(100.0, 500.0))
                .scroll(ScrollSpec::default());
            for (index, item) in review.rows.iter().enumerate() {
                list = list.child(item_row(state, theme, item, index));
            }
            panel = panel.child(intro).child(list);
            bottom = bottom
                .child(toggle_switch(
                    "review-suggested",
                    "Save as suggestions",
                    review.suggested,
                    theme,
                    |s| {
                        if let Some(r) = &mut s.tag_review {
                            r.suggested = !r.suggested;
                        }
                    },
                ))
                .child(
                    text("Save as suggestions")
                        .font(TYPE_META)
                        .color(theme.text_secondary)
                        .min_w(0.0)
                        .shrink()
                        .truncate(),
                )
                .child(el().grow(1.0))
                .child(modal_button(
                    "review-cancel",
                    "Cancel",
                    false,
                    theme,
                    |s, _| s.close_dialog(),
                ));
            if more {
                bottom = bottom.child(modal_button(
                    "review-next",
                    "Skip page",
                    false,
                    theme,
                    |s, _| s.next_tag_page(),
                ));
            }
            if chosen > 0 && !busy && !state.is_read_only() {
                let label = match (review.suggested, more) {
                    (true, false) => "Save suggestions",
                    (false, false) => "Add tags",
                    (_, true) => "Save page and continue",
                };
                bottom = bottom.child(modal_button("review-save", label, true, theme, |s, _| {
                    s.save_reviewed_tags()
                }));
            }
            return modal_scrim(
                "dialog-scrim",
                theme,
                DesktopState::close_dialog,
                panel.child(bottom),
            );
        }
    }
    panel = panel.child(intro);
    if review.phase != Phase::Saving {
        let label = if review.phase == Phase::Failed {
            "Close"
        } else {
            "Cancel"
        };
        bottom = bottom.child(el().grow(1.0)).child(modal_button(
            "review-cancel",
            label,
            false,
            theme,
            |s, _| s.close_dialog(),
        ));
        panel = panel.child(bottom);
    }
    modal_scrim("dialog-scrim", theme, DesktopState::close_dialog, panel)
}

fn item_row(state: &DesktopState, theme: &PhoenixTheme, item: &ItemRow, index: usize) -> El {
    let mut thumb = el()
        .size(60.0, 60.0)
        .radius(6.0)
        .clip_rounded(6.0)
        .center()
        .fill(theme.sidebar);
    if let Some(pixels) = item
        .thumb
        .as_ref()
        .and_then(|path| assets::load_tile_async(path, state.waker.clone()))
    {
        thumb = thumb.pixels_fit(&pixels, SurfaceFit::Fit);
    } else {
        thumb = thumb.child(icon(&assets::SPARKLE, 16.0).color(theme.text_tertiary));
    }
    let mut detail = col().grow(1.0).shrink().min_w(0.0).gap(6.0).child(
        text(&item.name)
            .font(TYPE_BODY_MEDIUM)
            .color(theme.text_primary)
            .w_full()
            .truncate(),
    );
    if let Some(reason) = &item.note {
        detail = detail.child(note(reason, theme.text_tertiary));
    }
    if !item.tags.is_empty() {
        let mut tags = row().w_full().flex_wrap().gap(5.0);
        for (choice, tag) in item.tags.iter().enumerate() {
            let on = tag.checked;
            let mut chip = row()
                .key(format!("review-tag-{index}-{choice}"))
                .h(27.0)
                .max_w(300.0)
                .px(8.0)
                .gap(5.0)
                .center_y()
                .radius(6.0)
                .role("button")
                .label(tag.name.clone())
                .focusable(true)
                .checked(on)
                .fill(if on { theme.selrow } else { theme.ctl })
                .hover_fill(theme.ctl_strong)
                .border(
                    1.0,
                    if on {
                        theme.accent.alpha(0.5)
                    } else {
                        theme.border
                    },
                )
                .on_press(move |s: &mut DesktopState| {
                    if let Some(t) = s
                        .tag_review
                        .as_mut()
                        .and_then(|r| r.rows.get_mut(index))
                        .and_then(|r| r.tags.get_mut(choice))
                    {
                        t.checked = !t.checked;
                    }
                })
                .child(icon(&assets::CHECK, 12.0).color(if on {
                    theme.accent
                } else {
                    rune::Color::TRANSPARENT
                }))
                .child(
                    text(&tag.name)
                        .font(TYPE_META_MEDIUM)
                        .color(if on {
                            theme.text_primary
                        } else {
                            theme.text_tertiary
                        })
                        .min_w(0.0)
                        .shrink()
                        .truncate(),
                );
            if let Some(bps) = tag.confidence_bps {
                chip = chip.child(
                    text(format!("{}%", (u32::from(bps) + 50) / 100))
                        .font(TYPE_MICRO_TABULAR)
                        .color(theme.text_secondary),
                );
            }
            tags = tags.child(chip);
        }
        detail = detail.child(tags);
    }
    row()
        .key(format!("review-item-{}", item.id.0))
        .w_full()
        .padding(12.0)
        .gap(12.0)
        .items_start()
        .radius(ui::RADIUS_PANEL)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(thumb)
        .child(detail)
}
