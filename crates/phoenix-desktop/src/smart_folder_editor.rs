//! Interactive multi-condition Smart Folder rule builder and editor (`command_palette` modal).
//!
//! Supports both creating new Smart Folders (seeded from the active filter strip and editable
//! rule-by-rule before saving) and editing existing Smart Folders in place (`Edit Rules…` from the
//! sidebar context menu or the modal's Saved Smart Folders list), including AND/OR tag matching,
//! included/excluded tags, media types, minimum rating, orientation, extensions, keyword/note/URL
//! text predicates, and boolean status flags, with Undo/Redo support.

use phoenix_core::MediaKind;
use rune::{Align, Color, Cx, El, ScrollSpec, TextEdit, Tx, col, el, row, text, text_input};

use super::{
    EDITOR_MODAL_WIDTH, MODAL_BUTTON_HEIGHT, MODAL_HEADER_HEIGHT, PALETTE_WINDOW_MARGIN,
    TYPE_CONTROL, TYPE_META, TYPE_MICRO, TYPE_MICRO_CONTROL, close_smart_folder_editor,
    modal_button, modal_header, modal_panel, modal_scrim, section_label, with_alpha,
};
use crate::assets;
use crate::state::{DesktopState, OrientationFilter, SmartFolderPreset};
use crate::theme as ui;
use crate::theme::PhoenixTheme;

/// Vertical padding inside the pinned footer action row (`py`).
const FOOTER_PADDING_Y: f32 = 10.0;
/// Pinned footer height (button + top/bottom padding + 1pt top divider).
const MODAL_FOOTER_HEIGHT: f32 = MODAL_BUTTON_HEIGHT + 2.0 * FOOTER_PADDING_Y + 1.0;
/// Modal outer border (1pt top + 1pt bottom) plus the header bottom divider (1pt).
const MODAL_CHROME_BORDERS: f32 = 3.0;
/// Minimum usable height of the scrolling editor body on compact windows.
const MIN_BODY_HEIGHT: f32 = 160.0;
/// Total vertical chrome excluded from the scrolling body's max height.
const MODAL_VERTICAL_CHROME: f32 =
    2.0 * PALETTE_WINDOW_MARGIN + MODAL_HEADER_HEIGHT + MODAL_FOOTER_HEIGHT + MODAL_CHROME_BORDERS;

impl DesktopState {
    /// Opens the Smart Folder rule builder seeded from the active filter strip.
    pub fn open_new_smart_folder_editor(&mut self) {
        self.filter_popover_open = false;
        self.command_palette_open = false;
        self.pairing_modal_open = false;
        let draft =
            self.smart_folder_preset_from_current_filter(String::new(), "Smart Folder".to_string());
        self.smart_folder_editing_id = None;
        self.load_smart_folder_draft(draft);
        self.smart_folder_editor_open = true;
    }

    /// Opens the Smart Folder rule builder to edit an existing saved Smart Folder in place.
    pub fn open_edit_smart_folder(&mut self, preset_id: &str) {
        let Some(preset) = self
            .smart_folders
            .iter()
            .find(|p| p.id == preset_id)
            .cloned()
        else {
            return;
        };
        self.filter_popover_open = false;
        self.command_palette_open = false;
        self.pairing_modal_open = false;
        self.smart_folder_editing_id = Some(preset.id.clone());
        self.load_smart_folder_draft(preset);
        self.smart_folder_editor_open = true;
    }

    fn load_smart_folder_draft(&mut self, mut preset: SmartFolderPreset) {
        if !preset.exact_tags.is_empty() {
            preset.tags_any = false;
        }
        self.smart_folder_clear_confirm = false;
        self.smart_folder_draft_name = preset.name.clone();
        self.smart_folder_draft_edit = TextEdit::new(&preset.name);
        self.smart_folder_tag_input.clear();
        self.smart_folder_tag_edit = TextEdit::default();
        self.smart_folder_exclude_tag_input.clear();
        self.smart_folder_exclude_tag_edit = TextEdit::default();
        self.smart_folder_ext_input.clear();
        self.smart_folder_ext_edit = TextEdit::default();
        self.smart_folder_query_edit = TextEdit::new(&preset.search_query);
        self.smart_folder_note_edit = TextEdit::new(&preset.extra.note_text);
        self.smart_folder_url_edit = TextEdit::new(&preset.extra.url_text);
        self.smart_folder_exif_edits =
            crate::filters::ExifFilterEdits::from_filter(&preset.extra.exif);
        self.smart_folder_draft = preset;
    }

    /// Synchronizes `smart_folder_draft.extra.exif` from the Smart Folder Editor EXIF inputs.
    pub fn sync_smart_folder_exif_from_edits(&mut self) {
        self.smart_folder_clear_confirm = false;
        self.smart_folder_draft.extra.exif = self.smart_folder_exif_edits.to_filter();
    }

    /// Clears only the camera/EXIF rules on the Smart Folder draft.
    pub fn clear_smart_folder_draft_exif(&mut self) {
        self.smart_folder_clear_confirm = false;
        self.smart_folder_exif_edits = crate::filters::ExifFilterEdits::default();
        self.smart_folder_draft.extra.exif = crate::filters::ExifFilter::default();
    }

    /// Adds any typed tag(s) in `smart_folder_tag_input` into `smart_folder_draft.tags`
    /// (or `exact_tags` when prefixed with `=`).
    pub fn commit_smart_folder_draft_tag(&mut self) {
        self.commit_smart_folder_draft_tag_inner(false);
    }

    /// Adds any typed tag(s) in `smart_folder_tag_input` into `smart_folder_draft.exact_tags`.
    pub fn commit_smart_folder_draft_exact_tag(&mut self) {
        self.commit_smart_folder_draft_tag_inner(true);
    }

    fn commit_smart_folder_draft_tag_inner(&mut self, force_exact: bool) {
        self.smart_folder_clear_confirm = false;
        let raw = std::mem::take(&mut self.smart_folder_tag_input);
        self.smart_folder_tag_edit = TextEdit::default();
        for piece in raw.split(',') {
            let trimmed = piece.trim();
            let (exact, rest) = if let Some(after) = trimmed.strip_prefix('=') {
                (true, after)
            } else {
                (force_exact, trimmed)
            };
            let clean = rest.trim().trim_start_matches('#').trim();
            if clean.is_empty() {
                continue;
            }
            if exact {
                self.smart_folder_draft
                    .tags
                    .retain(|t| !t.eq_ignore_ascii_case(clean));
                if !self
                    .smart_folder_draft
                    .exact_tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(clean))
                {
                    self.smart_folder_draft.exact_tags.push(clean.to_string());
                }
                self.smart_folder_draft.tags_any = false;
            } else {
                self.smart_folder_draft
                    .exact_tags
                    .retain(|t| !t.eq_ignore_ascii_case(clean));
                if !self
                    .smart_folder_draft
                    .tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(clean))
                {
                    self.smart_folder_draft.tags.push(clean.to_string());
                }
            }
        }
    }

    /// Switches an included Smart Folder draft tag between recursive (`tags`) and exact
    /// (`exact_tags`).
    pub fn toggle_smart_folder_draft_tag_exact(&mut self, tag: &str) {
        self.smart_folder_clear_confirm = false;
        if let Some(pos) = self
            .smart_folder_draft
            .tags
            .iter()
            .position(|t| t.eq_ignore_ascii_case(tag))
        {
            let name = self.smart_folder_draft.tags.remove(pos);
            if !self
                .smart_folder_draft
                .exact_tags
                .iter()
                .any(|t| t.eq_ignore_ascii_case(&name))
            {
                self.smart_folder_draft.exact_tags.push(name);
            }
            self.smart_folder_draft.tags_any = false;
        } else if let Some(pos) = self
            .smart_folder_draft
            .exact_tags
            .iter()
            .position(|t| t.eq_ignore_ascii_case(tag))
        {
            let name = self.smart_folder_draft.exact_tags.remove(pos);
            if !self
                .smart_folder_draft
                .tags
                .iter()
                .any(|t| t.eq_ignore_ascii_case(&name))
            {
                self.smart_folder_draft.tags.push(name);
            }
        }
    }

    /// Adds any typed excluded tag(s) into `smart_folder_draft.excluded_tags`
    /// (or `exact_excluded_tags` when prefixed with `=`).
    pub fn commit_smart_folder_draft_exclude_tag(&mut self) {
        self.commit_smart_folder_draft_exclude_tag_inner(false);
    }

    /// Adds any typed excluded tag(s) into `smart_folder_draft.exact_excluded_tags`.
    pub fn commit_smart_folder_draft_exact_exclude_tag(&mut self) {
        self.commit_smart_folder_draft_exclude_tag_inner(true);
    }

    fn commit_smart_folder_draft_exclude_tag_inner(&mut self, force_exact: bool) {
        self.smart_folder_clear_confirm = false;
        let raw = std::mem::take(&mut self.smart_folder_exclude_tag_input);
        self.smart_folder_exclude_tag_edit = TextEdit::default();
        for piece in raw.split(',') {
            let trimmed = piece.trim();
            let (exact, rest) = if let Some(after) = trimmed.strip_prefix('=') {
                (true, after)
            } else {
                (force_exact, trimmed)
            };
            let clean = rest.trim().trim_start_matches('#').trim();
            if clean.is_empty() {
                continue;
            }
            if exact {
                self.smart_folder_draft
                    .excluded_tags
                    .retain(|t| !t.eq_ignore_ascii_case(clean));
                if !self
                    .smart_folder_draft
                    .exact_excluded_tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(clean))
                {
                    self.smart_folder_draft
                        .exact_excluded_tags
                        .push(clean.to_string());
                }
            } else {
                self.smart_folder_draft
                    .exact_excluded_tags
                    .retain(|t| !t.eq_ignore_ascii_case(clean));
                if !self
                    .smart_folder_draft
                    .excluded_tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(clean))
                {
                    self.smart_folder_draft
                        .excluded_tags
                        .push(clean.to_string());
                }
            }
        }
    }

    /// Switches an excluded Smart Folder draft tag between recursive (`excluded_tags`) and exact
    /// (`exact_excluded_tags`).
    pub fn toggle_smart_folder_draft_exclude_tag_exact(&mut self, tag: &str) {
        self.smart_folder_clear_confirm = false;
        if let Some(pos) = self
            .smart_folder_draft
            .excluded_tags
            .iter()
            .position(|t| t.eq_ignore_ascii_case(tag))
        {
            let name = self.smart_folder_draft.excluded_tags.remove(pos);
            if !self
                .smart_folder_draft
                .exact_excluded_tags
                .iter()
                .any(|t| t.eq_ignore_ascii_case(&name))
            {
                self.smart_folder_draft.exact_excluded_tags.push(name);
            }
        } else if let Some(pos) = self
            .smart_folder_draft
            .exact_excluded_tags
            .iter()
            .position(|t| t.eq_ignore_ascii_case(tag))
        {
            let name = self.smart_folder_draft.exact_excluded_tags.remove(pos);
            if !self
                .smart_folder_draft
                .excluded_tags
                .iter()
                .any(|t| t.eq_ignore_ascii_case(&name))
            {
                self.smart_folder_draft.excluded_tags.push(name);
            }
        }
    }

    /// Adds any typed extension(s) into `smart_folder_draft.extensions`.
    pub fn commit_smart_folder_draft_ext(&mut self) {
        self.smart_folder_clear_confirm = false;
        let raw = std::mem::take(&mut self.smart_folder_ext_input);
        self.smart_folder_ext_edit = TextEdit::default();
        for piece in raw.split([',', ' ']) {
            let clean = piece.trim().trim_start_matches('.').to_ascii_lowercase();
            if !clean.is_empty() && !self.smart_folder_draft.extensions.contains(&clean) {
                self.smart_folder_draft.extensions.push(clean);
            }
        }
    }

    /// Arms the inline two-step confirmation for clearing all Smart Folder draft rules.
    pub fn request_clear_smart_folder_rules(&mut self) {
        self.smart_folder_clear_confirm = true;
    }

    /// Cancels a pending `Clear Rules` confirmation.
    pub fn cancel_clear_smart_folder_rules(&mut self) {
        self.smart_folder_clear_confirm = false;
    }

    /// Resets all rules on the current Smart Folder draft while keeping its id and name.
    pub fn clear_smart_folder_draft_rules(&mut self) {
        self.smart_folder_clear_confirm = false;
        let id = self.smart_folder_draft.id.clone();
        let name = self.smart_folder_draft_name.clone();
        self.smart_folder_draft = SmartFolderPreset::new(id, name);
        self.smart_folder_tag_input.clear();
        self.smart_folder_tag_edit = TextEdit::default();
        self.smart_folder_exclude_tag_input.clear();
        self.smart_folder_exclude_tag_edit = TextEdit::default();
        self.smart_folder_ext_input.clear();
        self.smart_folder_ext_edit = TextEdit::default();
        self.smart_folder_query_edit = TextEdit::default();
        self.smart_folder_note_edit = TextEdit::default();
        self.smart_folder_url_edit = TextEdit::default();
        self.smart_folder_exif_edits = crate::filters::ExifFilterEdits::default();
    }

    /// Persists the interactive Smart Folder draft (creating a new preset or updating an existing
    /// preset in place with Undo support).
    pub fn save_smart_folder_draft_preset(&mut self) -> bool {
        self.smart_folder_clear_confirm = false;
        if self.reject_if_read_only("save a Smart Folder") {
            return false;
        }
        let name = self.smart_folder_draft_name.trim().to_string();
        if name.is_empty() {
            self.status_toast = Some("Enter a name for this Smart Folder".to_string());
            return false;
        }
        self.commit_smart_folder_draft_tag();
        self.commit_smart_folder_draft_exclude_tag();
        self.commit_smart_folder_draft_ext();
        if !self.smart_folder_draft.exact_tags.is_empty() {
            self.smart_folder_draft.tags_any = false;
        }
        self.smart_folder_draft.extra.exif = self.smart_folder_exif_edits.to_filter();

        if let Some(edit_id) = self.smart_folder_editing_id.clone() {
            let Some(idx) = self.smart_folders.iter().position(|p| p.id == edit_id) else {
                return false;
            };
            let old = self.smart_folders[idx].clone();
            let mut updated = self.smart_folder_draft.clone();
            updated.id = edit_id.clone();
            updated.name = name.clone();
            let old_snap = crate::undo::SmartFolderSnapshot::new(old);
            let new_snap = crate::undo::SmartFolderSnapshot::new(updated.clone());
            let before = self.smart_folders.clone();
            self.smart_folders[idx] = updated;
            if !self.commit_smart_folders(before) {
                return false;
            }
            if old_snap != new_snap {
                self.record_undo(
                    format!("Update Smart Folder “{name}”"),
                    crate::undo::Edit::SmartFolderFilter(old_snap),
                    crate::undo::Edit::SmartFolderFilter(new_snap),
                );
            }
            if self.active_smart_folder.as_deref() == Some(edit_id.as_str()) {
                self.apply_smart_folder(&edit_id);
            }
            self.status_toast = Some(format!("Updated Smart Folder “{name}”"));
            return true;
        }

        static LAST_STAMP: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let stamp = {
            let mut last = LAST_STAMP.lock().unwrap_or_else(|e| e.into_inner());
            *last = now.max(*last + 1);
            *last
        };
        let mut id = format!("smart-{stamp}");
        while self.smart_folders.iter().any(|p| p.id == id) {
            id.push('x');
        }
        let mut created = self.smart_folder_draft.clone();
        created.id = id;
        created.name = name.clone();
        let before = self.smart_folders.clone();
        self.smart_folders.push(created);
        if !self.commit_smart_folders(before) {
            return false;
        }
        self.status_toast = Some(format!("Saved Smart Folder “{name}”"));
        true
    }
}

pub fn smart_folder_editor_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
) -> El {
    let (window_w, window_h) = cx.window_size();
    let width = EDITOR_MODAL_WIDTH
        .max(540.0)
        .min((window_w - 2.0 * PALETTE_WINDOW_MARGIN).max(320.0));
    modal_scrim(
        "smart-folder-editor-scrim",
        theme,
        close_smart_folder_editor,
        smart_folder_panel(state, theme, width, window_h),
    )
}

fn preset_summary_lines(preset: &SmartFolderPreset) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(stars) = preset.min_rating {
        lines.push(format!("Rating: {stars}★ and up"));
    }
    if !preset.kinds.is_empty() {
        let kinds: Vec<&str> = preset
            .kinds
            .iter()
            .map(|kind| match kind {
                MediaKind::Image => "Image",
                MediaKind::AnimatedImage => "Animated / GIF",
                MediaKind::Video => "Video",
                MediaKind::Other => "Other",
            })
            .collect();
        lines.push(format!("Media types: {}", kinds.join(", ")));
    }
    if !preset.extensions.is_empty() {
        let all_fonts_present = phoenix_core::ingest::FONT_EXTENSIONS
            .iter()
            .all(|f| preset.extensions.iter().any(|e| e.eq_ignore_ascii_case(f)));
        if all_fonts_present {
            let extra: Vec<String> = preset
                .extensions
                .iter()
                .filter(|e| !phoenix_core::ingest::is_font_ext(e))
                .map(|e| e.to_uppercase())
                .collect();
            if extra.is_empty() {
                lines.push("Fonts (TTF, OTF, WOFF, WOFF2, TTC)".to_string());
            } else {
                lines.push(format!("Fonts + {}", extra.join(", ")));
            }
        } else {
            let exts: Vec<String> = preset.extensions.iter().map(|e| e.to_uppercase()).collect();
            lines.push(format!("Extensions: {}", exts.join(", ")));
        }
    }
    if let Some(orientation) = preset.orientation {
        lines.push(format!(
            "Orientation: {}",
            match orientation {
                OrientationFilter::Portrait => "Portrait",
                OrientationFilter::Landscape => "Landscape",
                OrientationFilter::Square => "Square",
            }
        ));
    }
    if let Some(color) = preset.color {
        lines.push(format!("Color: {}", color.label()));
    }
    if preset.unseen_only {
        lines.push("Unseen only".to_string());
    }
    if preset.favourites_only {
        lines.push("Favorites only".to_string());
    }
    if !preset.tags.is_empty() {
        let mode = if preset.tags_any && preset.exact_tags.is_empty() {
            "ANY"
        } else {
            "ALL"
        };
        let tags: Vec<String> = preset.tags.iter().map(|t| format!("#{t}")).collect();
        lines.push(format!("Tags ({mode}): {}", tags.join(", ")));
    }
    if !preset.exact_tags.is_empty() {
        let tags: Vec<String> = preset
            .exact_tags
            .iter()
            .map(|t| format!("#{t} (exact)"))
            .collect();
        lines.push(format!("Exact tags: {}", tags.join(", ")));
    }
    if !preset.excluded_tags.is_empty() {
        let tags: Vec<String> = preset
            .excluded_tags
            .iter()
            .map(|t| format!("−#{t}"))
            .collect();
        lines.push(format!("Exclude tags: {}", tags.join(", ")));
    }
    if !preset.exact_excluded_tags.is_empty() {
        let tags: Vec<String> = preset
            .exact_excluded_tags
            .iter()
            .map(|t| format!("−#{t} (exact)"))
            .collect();
        lines.push(format!("Exclude exact tags: {}", tags.join(", ")));
    }
    if !preset.oklab_bins.is_empty() {
        lines.push(format!(
            "Palette colors: {} bin(s)",
            preset.oklab_bins.len()
        ));
    }
    if !preset.search_query.trim().is_empty() {
        lines.push(format!("Search: “{}”", preset.search_query.trim()));
    }
    if !preset.extra.note_text.trim().is_empty() {
        lines.push(format!(
            "Notes contain: “{}”",
            preset.extra.note_text.trim()
        ));
    }
    if !preset.extra.url_text.trim().is_empty() {
        lines.push(format!("URL contains: “{}”", preset.extra.url_text.trim()));
    }
    if preset.extra.has_note == Some(true) {
        lines.push("Has note".to_string());
    }
    if preset.extra.has_url == Some(true) {
        lines.push("Has source URL".to_string());
    }
    if !preset.extra.exif.camera_text.trim().is_empty() {
        lines.push(format!(
            "Camera: “{}”",
            preset.extra.exif.camera_text.trim()
        ));
    }
    if !preset.extra.exif.lens_text.trim().is_empty() {
        lines.push(format!("Lens: “{}”", preset.extra.exif.lens_text.trim()));
    }
    if !preset.extra.exif.iso.is_unbounded() {
        let iso = preset.extra.exif.iso;
        lines.push(match (iso.min, iso.max) {
            (Some(lo), Some(hi)) if lo == hi => format!("ISO: {lo}"),
            (Some(lo), Some(hi)) => format!("ISO: {lo}–{hi}"),
            (Some(lo), None) => format!("ISO ≥ {lo}"),
            (None, Some(hi)) => format!("ISO ≤ {hi}"),
            (None, None) => unreachable!(),
        });
    }
    if !preset.extra.exif.aperture.is_unbounded() {
        let ap = preset.extra.exif.aperture;
        lines.push(match (ap.min, ap.max) {
            (Some(lo), Some(hi)) if (lo - hi).abs() < 0.01 => format!("Aperture: f/{lo:.1}"),
            (Some(lo), Some(hi)) => format!("Aperture: f/{lo:.1}–f/{hi:.1}"),
            (Some(lo), None) => format!("Aperture ≥ f/{lo:.1}"),
            (None, Some(hi)) => format!("Aperture ≤ f/{hi:.1}"),
            (None, None) => unreachable!(),
        });
    }
    if !preset.extra.exif.focal_length_mm.is_unbounded() {
        let fl = preset.extra.exif.focal_length_mm;
        lines.push(match (fl.min, fl.max) {
            (Some(lo), Some(hi)) if (lo - hi).abs() < 0.1 => format!("Focal length: {lo:.0} mm"),
            (Some(lo), Some(hi)) => format!("Focal length: {lo:.0}–{hi:.0} mm"),
            (Some(lo), None) => format!("Focal length ≥ {lo:.0} mm"),
            (None, Some(hi)) => format!("Focal length ≤ {hi:.0} mm"),
            (None, None) => unreachable!(),
        });
    }
    if !preset.extra.exif.exposure_secs.is_unbounded() {
        let ex = preset.extra.exif.exposure_secs;
        let fmt = |s: f64| {
            phoenix_media::exif_meta::format_exposure_secs(s).unwrap_or_else(|| format!("{s:.4} s"))
        };
        lines.push(match (ex.min, ex.max) {
            (Some(lo), Some(hi)) if (lo - hi).abs() < 1e-6 => format!("Shutter: {}", fmt(lo)),
            (Some(lo), Some(hi)) => format!("Shutter: {} – {}", fmt(lo), fmt(hi)),
            (Some(lo), None) => format!("Shutter ≥ {}", fmt(lo)),
            (None, Some(hi)) => format!("Shutter ≤ {}", fmt(hi)),
            (None, None) => unreachable!(),
        });
    }
    if let Some(has_gps) = preset.extra.exif.has_gps {
        lines.push(if has_gps {
            "Has GPS location".to_string()
        } else {
            "No GPS location".to_string()
        });
    }
    if let Some(bbox) = preset.extra.exif.gps_bbox {
        lines.push(format!(
            "GPS area: {:.2},{:.2}–{:.2},{:.2}",
            bbox.min_lat, bbox.min_lon, bbox.max_lat, bbox.max_lon
        ));
    }
    if preset.untagged_only || preset.tag_untagged {
        lines.push("Untagged only".to_string());
    }
    if preset.unsorted_only {
        lines.push("Unsorted only".to_string());
    }
    lines
}

fn rule_chip(
    key: impl Into<String>,
    label: impl Into<String>,
    active: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    let label = label.into();
    el().key(key.into())
        .h(22.0)
        .px(8.0)
        .radius(4.0)
        .center()
        .role("button")
        .label(label.clone())
        .focusable(true)
        .fill(if active {
            with_alpha(theme.accent, 0.18)
        } else {
            theme.ctl
        })
        .hover_fill(if active {
            with_alpha(theme.accent, 0.26)
        } else {
            theme.ctl_strong
        })
        .border(1.0, if active { theme.accent } else { theme.border })
        .on_press(on_press)
        .child(text(label).font(TYPE_MICRO_CONTROL).color(if active {
            theme.text_primary
        } else {
            theme.text_secondary
        }))
}

fn removable_pill(
    key: impl Into<String>,
    label: String,
    theme: &PhoenixTheme,
    on_remove: impl Fn(&mut DesktopState) + 'static,
) -> El {
    row()
        .key(key.into())
        .h(22.0)
        .px(7.0)
        .gap(4.0)
        .radius(11.0)
        .center_y()
        .role("button")
        .label(format!("Remove {label}"))
        .focusable(true)
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .border(1.0, theme.border)
        .on_press(on_remove)
        .child(
            text(format!("{label} ×"))
                .font(TYPE_MICRO_CONTROL)
                .color(theme.text_primary),
        )
}

fn saved_smart_folders_list(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    if state.smart_folders.is_empty() {
        return None;
    }
    let mut list = col()
        .key("smart-folder-saved")
        .w_full()
        .gap(4.0)
        .child(section_label(
            &format!("Saved Smart Folders ({})", state.smart_folders.len()),
            theme,
        ));
    for (index, preset) in state.smart_folders.iter().enumerate() {
        let preset_id = preset.id.clone();
        let editing_this = state.smart_folder_editing_id.as_deref() == Some(preset.id.as_str());
        list = list.child(
            row()
                .key(format!("smart-folder-saved-{index}"))
                .w_full()
                .gap(ui::GAP_ROW)
                .center_y()
                .child(
                    text(preset.name.clone())
                        .font(TYPE_META)
                        .color(theme.text_primary)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    text(preset.summary())
                        .key(format!("smart-folder-saved-summary-{index}"))
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(rule_chip(
                    format!("smart-folder-saved-edit-{index}"),
                    if editing_this { "Editing" } else { "Edit" },
                    editing_this,
                    theme,
                    move |s: &mut DesktopState| s.open_edit_smart_folder(&preset_id),
                )),
        );
    }
    Some(list)
}

fn save_smart_folder_draft(state: &mut DesktopState) {
    if state.save_smart_folder_draft_preset() {
        close_smart_folder_editor(state);
    }
}

fn tag_rule_pill(
    key: String,
    label: String,
    exact: bool,
    theme: &PhoenixTheme,
    on_toggle_exact: impl Fn(&mut DesktopState) + 'static,
    on_remove: impl Fn(&mut DesktopState) + 'static,
) -> El {
    let toggle_key = format!("{key}-exact");
    let remove_key = format!("{key}-remove");
    let toggle_help = if exact {
        "Exact only — child tags are not included (click to include children)"
    } else {
        "Include children — click to match this tag only"
    };
    row()
        .key(key)
        .h(22.0)
        .pl(7.0)
        .pr(4.0)
        .gap(4.0)
        .radius(11.0)
        .center_y()
        .fill(if exact {
            with_alpha(theme.accent, 0.14)
        } else {
            theme.ctl
        })
        .border(1.0, if exact { theme.accent } else { theme.border })
        .child(
            text(label.clone())
                .font(TYPE_MICRO_CONTROL)
                .color(theme.text_primary),
        )
        .child(
            el().key(toggle_key)
                .h(16.0)
                .px(4.0)
                .radius(8.0)
                .center()
                .role("switch")
                .label(format!(
                    "{} exact match for {label}",
                    if exact { "Disable" } else { "Enable" }
                ))
                .help(toggle_help)
                .checked(exact)
                .focusable(true)
                .fill(if exact {
                    with_alpha(theme.accent, 0.24)
                } else {
                    theme.surface
                })
                .hover_fill(theme.ctl_strong)
                .on_press(on_toggle_exact)
                .child(text("Exact").font(TYPE_MICRO).color(if exact {
                    theme.text_primary
                } else {
                    theme.text_tertiary
                })),
        )
        .child(
            el().key(remove_key)
                .size(16.0, 16.0)
                .radius(8.0)
                .center()
                .role("button")
                .label(format!("Remove {label}"))
                .focusable(true)
                .hover_fill(theme.ctl_strong)
                .on_press(on_remove)
                .child(
                    text("×")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_secondary),
                ),
        )
}

fn rules_builder_section(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let draft = &state.smart_folder_draft;
    let has_exact_includes = !draft.exact_tags.is_empty();

    // 1. Tag Match Mode (AND / OR) + Included Tags (recursive + exact)
    let mut inc_tags_row = row().key("sf-inc-tags-row").w_full().flex_wrap().gap(5.0);
    let mut any_chip = rule_chip(
        "sf-rule-tags-any",
        "Match ANY tag (OR)",
        draft.tags_any && !has_exact_includes,
        theme,
        |s: &mut DesktopState| {
            s.smart_folder_clear_confirm = false;
            if !s.smart_folder_draft.exact_tags.is_empty() {
                s.smart_folder_draft.tags_any = false;
                s.status_toast = Some(
                    "Exact-match tags only support Match ALL (AND) — switch exact tags back to recursive or remove them first"
                        .to_string(),
                );
                return;
            }
            s.smart_folder_draft.tags_any = true;
        },
    );
    if has_exact_includes {
        any_chip = any_chip
            .opacity(0.45)
            .help("Exact-match tags only support Match ALL (AND)");
    }
    inc_tags_row = inc_tags_row
        .child(rule_chip(
            "sf-rule-tags-all",
            "Match ALL tags (AND)",
            !draft.tags_any || has_exact_includes,
            theme,
            |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft.tags_any = false;
            },
        ))
        .child(any_chip);
    for (i, tag) in draft.tags.iter().enumerate() {
        let target_toggle = tag.clone();
        let target_remove = tag.clone();
        inc_tags_row = inc_tags_row.child(tag_rule_pill(
            format!("sf-inc-tag-{i}"),
            format!("#{tag}"),
            false,
            theme,
            move |s: &mut DesktopState| s.toggle_smart_folder_draft_tag_exact(&target_toggle),
            move |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft.tags.retain(|t| t != &target_remove);
            },
        ));
    }
    for (i, tag) in draft.exact_tags.iter().enumerate() {
        let target_toggle = tag.clone();
        let target_remove = tag.clone();
        inc_tags_row = inc_tags_row.child(tag_rule_pill(
            format!("sf-inc-exact-tag-{i}"),
            format!("#{tag} (exact)"),
            true,
            theme,
            move |s: &mut DesktopState| s.toggle_smart_folder_draft_tag_exact(&target_toggle),
            move |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft
                    .exact_tags
                    .retain(|t| t != &target_remove);
            },
        ));
    }

    let add_inc_tag = row()
        .key("sf-add-tag-wrap")
        .w_full()
        .gap(5.0)
        .center_y()
        .child(
            text_input(&state.smart_folder_tag_edit, TYPE_CONTROL)
                .key("sf-add-tag-input")
                .single_line()
                .max_len(120)
                .h(24.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(theme.surface)
                .radius(4.0)
                .px(6.0)
                .focusable(true)
                .label("Include tag")
                .placeholder(
                    "Include tag (comma-separated, =tag for exact)…",
                    theme.text_tertiary,
                )
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(|s: &mut DesktopState| &mut s.smart_folder_tag_edit)
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.smart_folder_tag_input
                        .clone_from(&s.smart_folder_tag_edit.text);
                })
                .on_submit(|s: &mut DesktopState, _tx| s.commit_smart_folder_draft_tag()),
        )
        .child(rule_chip(
            "sf-add-tag-btn",
            "+ Tag",
            false,
            theme,
            |s: &mut DesktopState| s.commit_smart_folder_draft_tag(),
        ))
        .child(rule_chip(
            "sf-add-exact-tag-btn",
            "+ Exact",
            false,
            theme,
            |s: &mut DesktopState| s.commit_smart_folder_draft_exact_tag(),
        ));

    // 2. Excluded Tags (NOT — recursive + exact)
    let mut exc_tags_row = row().key("sf-exc-tags-row").w_full().flex_wrap().gap(5.0);
    for (i, tag) in draft.excluded_tags.iter().enumerate() {
        let target_toggle = tag.clone();
        let target_remove = tag.clone();
        exc_tags_row = exc_tags_row.child(tag_rule_pill(
            format!("sf-exc-tag-{i}"),
            format!("−#{tag}"),
            false,
            theme,
            move |s: &mut DesktopState| {
                s.toggle_smart_folder_draft_exclude_tag_exact(&target_toggle)
            },
            move |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft
                    .excluded_tags
                    .retain(|t| t != &target_remove);
            },
        ));
    }
    for (i, tag) in draft.exact_excluded_tags.iter().enumerate() {
        let target_toggle = tag.clone();
        let target_remove = tag.clone();
        exc_tags_row = exc_tags_row.child(tag_rule_pill(
            format!("sf-exc-exact-tag-{i}"),
            format!("−#{tag} (exact)"),
            true,
            theme,
            move |s: &mut DesktopState| {
                s.toggle_smart_folder_draft_exclude_tag_exact(&target_toggle)
            },
            move |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft
                    .exact_excluded_tags
                    .retain(|t| t != &target_remove);
            },
        ));
    }
    let add_exc_tag = row()
        .key("sf-exc-tag-wrap")
        .w_full()
        .gap(5.0)
        .center_y()
        .child(
            text_input(&state.smart_folder_exclude_tag_edit, TYPE_CONTROL)
                .key("sf-exc-tag-input")
                .single_line()
                .max_len(120)
                .h(24.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(theme.surface)
                .radius(4.0)
                .px(6.0)
                .focusable(true)
                .label("Exclude tag")
                .placeholder("Exclude tag (NOT, =tag for exact)…", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(|s: &mut DesktopState| &mut s.smart_folder_exclude_tag_edit)
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.smart_folder_exclude_tag_input
                        .clone_from(&s.smart_folder_exclude_tag_edit.text);
                })
                .on_submit(|s: &mut DesktopState, _tx| s.commit_smart_folder_draft_exclude_tag()),
        )
        .child(rule_chip(
            "sf-exc-tag-btn",
            "- Exclude",
            false,
            theme,
            |s: &mut DesktopState| s.commit_smart_folder_draft_exclude_tag(),
        ))
        .child(rule_chip(
            "sf-exc-exact-tag-btn",
            "- Exact",
            false,
            theme,
            |s: &mut DesktopState| s.commit_smart_folder_draft_exact_exclude_tag(),
        ));

    // 3. Media types, rating, orientation & status flags
    let mut kinds_row = row().key("sf-kinds-row").w_full().flex_wrap().gap(5.0);
    for (key, label, kind) in [
        ("sf-kind-image", "Image", MediaKind::Image),
        ("sf-kind-animated", "Animated", MediaKind::AnimatedImage),
        ("sf-kind-video", "Video", MediaKind::Video),
        ("sf-kind-other", "Other", MediaKind::Other),
    ] {
        let on = draft.kinds.contains(&kind);
        kinds_row = kinds_row.child(rule_chip(
            key,
            label,
            on,
            theme,
            move |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                if let Some(pos) = s.smart_folder_draft.kinds.iter().position(|k| *k == kind) {
                    s.smart_folder_draft.kinds.remove(pos);
                } else {
                    s.smart_folder_draft.kinds.push(kind);
                    // Fonts are matched by extension, which would narrow this kind to nothing.
                    s.smart_folder_draft
                        .extensions
                        .retain(|e| !phoenix_core::ingest::is_font_ext(e));
                }
            },
        ));
    }
    let fonts_on = phoenix_core::ingest::FONT_EXTENSIONS
        .iter()
        .all(|f| draft.extensions.iter().any(|e| e.eq_ignore_ascii_case(f)));
    kinds_row = kinds_row.child(rule_chip(
        "sf-kind-font",
        "Fonts",
        fonts_on,
        theme,
        move |s: &mut DesktopState| {
            s.smart_folder_clear_confirm = false;
            if fonts_on {
                s.smart_folder_draft
                    .extensions
                    .retain(|e| !phoenix_core::ingest::is_font_ext(e));
            } else {
                s.smart_folder_draft.kinds.clear();
                for ext in phoenix_core::ingest::FONT_EXTENSIONS {
                    if !s
                        .smart_folder_draft
                        .extensions
                        .iter()
                        .any(|e| e.eq_ignore_ascii_case(ext))
                    {
                        s.smart_folder_draft.extensions.push((*ext).to_string());
                    }
                }
            }
        },
    ));
    for (key, label, orient) in [
        ("sf-orient-any", "Any shape", None),
        (
            "sf-orient-portrait",
            "Portrait",
            Some(OrientationFilter::Portrait),
        ),
        (
            "sf-orient-landscape",
            "Landscape",
            Some(OrientationFilter::Landscape),
        ),
        (
            "sf-orient-square",
            "Square",
            Some(OrientationFilter::Square),
        ),
    ] {
        let on = draft.orientation == orient;
        kinds_row = kinds_row.child(rule_chip(
            key,
            label,
            on,
            theme,
            move |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft.orientation = orient;
            },
        ));
    }

    let mut rating_flags = row().key("sf-rating-flags").w_full().flex_wrap().gap(5.0);
    for stars in 0..=5u8 {
        let target = (stars > 0).then_some(stars);
        let label = if stars == 0 {
            "Any ★".to_string()
        } else {
            format!("{stars}★+")
        };
        rating_flags = rating_flags.child(rule_chip(
            format!("sf-rating-{stars}"),
            label,
            draft.min_rating == target,
            theme,
            move |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft.min_rating = target;
            },
        ));
    }
    rating_flags = rating_flags
        .child(rule_chip(
            "sf-flag-fav",
            "Favorites",
            draft.favourites_only,
            theme,
            |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft.favourites_only = !s.smart_folder_draft.favourites_only;
            },
        ))
        .child(rule_chip(
            "sf-flag-unseen",
            "Unseen",
            draft.unseen_only,
            theme,
            |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft.unseen_only = !s.smart_folder_draft.unseen_only;
            },
        ))
        .child(rule_chip(
            "sf-flag-untagged",
            "Untagged",
            draft.untagged_only,
            theme,
            |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft.untagged_only = !s.smart_folder_draft.untagged_only;
            },
        ))
        .child(rule_chip(
            "sf-flag-unsorted",
            "Unsorted",
            draft.unsorted_only,
            theme,
            |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft.unsorted_only = !s.smart_folder_draft.unsorted_only;
            },
        ));
    if state.smart_folder_clear_confirm {
        rating_flags = rating_flags
            .child(
                el().key("sf-clear-rules-confirm")
                    .h(22.0)
                    .px(8.0)
                    .radius(5.0)
                    .fill(with_alpha(theme.destructive, 0.16))
                    .hover_fill(with_alpha(theme.destructive, 0.26))
                    .border(1.0, theme.destructive)
                    .center()
                    .role("button")
                    .label("Confirm clearing all draft rules")
                    .focusable(true)
                    .on_press(|s: &mut DesktopState| s.clear_smart_folder_draft_rules())
                    .child(
                        text("Confirm Clear")
                            .font(TYPE_MICRO_CONTROL)
                            .color(theme.destructive),
                    ),
            )
            .child(
                el().key("sf-clear-rules-cancel")
                    .h(22.0)
                    .px(8.0)
                    .radius(5.0)
                    .fill(theme.ctl)
                    .hover_fill(theme.ctl_strong)
                    .border(1.0, theme.border)
                    .center()
                    .role("button")
                    .label("Cancel clearing draft rules")
                    .focusable(true)
                    .on_press(|s: &mut DesktopState| s.cancel_clear_smart_folder_rules())
                    .child(
                        text("Cancel")
                            .font(TYPE_MICRO_CONTROL)
                            .color(theme.text_secondary),
                    ),
            );
    } else {
        rating_flags = rating_flags.child(
            el().key("sf-clear-rules")
                .h(22.0)
                .px(8.0)
                .radius(5.0)
                .border(1.0, theme.border)
                .center()
                .hover_fill(theme.hover)
                .role("button")
                .label("Clear all draft rules")
                .focusable(true)
                .on_press(|s: &mut DesktopState| s.request_clear_smart_folder_rules())
                .child(
                    text("Clear Rules")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.destructive),
                ),
        );
    }

    // 4. Extensions + Keyword / Notes / URL rules
    let mut ext_row = row().key("sf-ext-row").w_full().flex_wrap().gap(5.0);
    for (i, ext) in draft.extensions.iter().enumerate() {
        let target = ext.clone();
        ext_row = ext_row.child(removable_pill(
            format!("sf-ext-{i}"),
            format!(".{ext}"),
            theme,
            move |s: &mut DesktopState| {
                s.smart_folder_clear_confirm = false;
                s.smart_folder_draft.extensions.retain(|e| e != &target);
            },
        ));
    }
    let ext_and_query = row()
        .key("sf-ext-query-row")
        .w_full()
        .gap(5.0)
        .center_y()
        .child(
            text_input(&state.smart_folder_ext_edit, TYPE_CONTROL)
                .key("sf-ext-input")
                .single_line()
                .max_len(80)
                .h(24.0)
                .w(150.0)
                .align_y(Align::Center)
                .fill(theme.surface)
                .radius(4.0)
                .px(6.0)
                .focusable(true)
                .label("File extension")
                .placeholder("Ext (svg, png)…", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(|s: &mut DesktopState| &mut s.smart_folder_ext_edit)
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.smart_folder_ext_input
                        .clone_from(&s.smart_folder_ext_edit.text);
                })
                .on_submit(|s: &mut DesktopState, _tx| s.commit_smart_folder_draft_ext()),
        )
        .child(rule_chip(
            "sf-ext-add-btn",
            "+ Ext",
            false,
            theme,
            |s: &mut DesktopState| s.commit_smart_folder_draft_ext(),
        ))
        .child(
            text_input(&state.smart_folder_query_edit, TYPE_CONTROL)
                .key("sf-query-input")
                .single_line()
                .max_len(160)
                .h(24.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(theme.surface)
                .radius(4.0)
                .px(6.0)
                .focusable(true)
                .label("Keyword condition")
                .placeholder("Keyword match…", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(|s: &mut DesktopState| &mut s.smart_folder_query_edit)
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.smart_folder_clear_confirm = false;
                    s.smart_folder_draft
                        .search_query
                        .clone_from(&s.smart_folder_query_edit.text);
                }),
        );

    let note_and_url = row()
        .key("sf-note-url-row")
        .w_full()
        .gap(5.0)
        .center_y()
        .child(
            text_input(&state.smart_folder_note_edit, TYPE_CONTROL)
                .key("sf-note-input")
                .single_line()
                .max_len(160)
                .h(24.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(theme.surface)
                .radius(4.0)
                .px(6.0)
                .focusable(true)
                .label("Notes condition")
                .placeholder("Notes contain…", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(|s: &mut DesktopState| &mut s.smart_folder_note_edit)
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.smart_folder_clear_confirm = false;
                    s.smart_folder_draft
                        .extra
                        .note_text
                        .clone_from(&s.smart_folder_note_edit.text);
                }),
        )
        .child(
            text_input(&state.smart_folder_url_edit, TYPE_CONTROL)
                .key("sf-url-input")
                .single_line()
                .max_len(200)
                .h(24.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(theme.surface)
                .radius(4.0)
                .px(6.0)
                .focusable(true)
                .label("Source URL condition")
                .placeholder("URL contains…", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(|s: &mut DesktopState| &mut s.smart_folder_url_edit)
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.smart_folder_clear_confirm = false;
                    s.smart_folder_draft
                        .extra
                        .url_text
                        .clone_from(&s.smart_folder_url_edit.text);
                }),
        );

    // 5. Camera / EXIF rules
    let exif_edits = &state.smart_folder_exif_edits;
    let exif_input = |key: &'static str,
                      label: &'static str,
                      placeholder: &'static str,
                      edit: &TextEdit,
                      max_len: usize,
                      accessor: fn(&mut DesktopState) -> &mut TextEdit| {
        text_input(edit, TYPE_CONTROL)
            .key(key)
            .single_line()
            .max_len(max_len)
            .h(24.0)
            .grow(1.0)
            .min_w(0.0)
            .align_y(Align::Center)
            .fill(theme.surface)
            .radius(4.0)
            .px(6.0)
            .focusable(true)
            .label(label)
            .placeholder(placeholder, theme.text_tertiary)
            .color(theme.text_primary)
            .caret_color(theme.accent)
            .on_edit(accessor)
            .on_input_change(|s: &mut DesktopState, _tx| {
                s.sync_smart_folder_exif_from_edits();
            })
    };
    let exif_header = {
        let mut hdr = row()
            .key("sf-exif-header")
            .w_full()
            .center_y()
            .gap(6.0)
            .child(
                text("Camera / EXIF")
                    .font(TYPE_MICRO_CONTROL)
                    .color(theme.text_secondary)
                    .grow(1.0),
            );
        if !draft.extra.exif.is_empty() {
            hdr = hdr.child(rule_chip(
                "sf-exif-clear",
                "Clear EXIF",
                false,
                theme,
                |s: &mut DesktopState| s.clear_smart_folder_draft_exif(),
            ));
        }
        hdr
    };
    let exif_cam_lens = row()
        .key("sf-exif-cam-lens-row")
        .w_full()
        .gap(5.0)
        .center_y()
        .child(exif_input(
            "sf-exif-camera-input",
            "Camera make or model",
            "Camera (Sony, Canon…)",
            &exif_edits.camera,
            120,
            |s| &mut s.smart_folder_exif_edits.camera,
        ))
        .child(exif_input(
            "sf-exif-lens-input",
            "Lens model",
            "Lens (50mm, 24-70…)",
            &exif_edits.lens,
            120,
            |s| &mut s.smart_folder_exif_edits.lens,
        ));
    let exif_iso_ap = row()
        .key("sf-exif-iso-ap-row")
        .w_full()
        .gap(5.0)
        .center_y()
        .child(text("ISO").font(TYPE_MICRO).color(theme.text_tertiary))
        .child(exif_input(
            "sf-exif-iso-min",
            "Minimum ISO",
            "min",
            &exif_edits.iso_min,
            12,
            |s| &mut s.smart_folder_exif_edits.iso_min,
        ))
        .child(exif_input(
            "sf-exif-iso-max",
            "Maximum ISO",
            "max",
            &exif_edits.iso_max,
            12,
            |s| &mut s.smart_folder_exif_edits.iso_max,
        ))
        .child(text("f/").font(TYPE_MICRO).color(theme.text_tertiary))
        .child(exif_input(
            "sf-exif-aperture-min",
            "Minimum aperture",
            "1.4",
            &exif_edits.aperture_min,
            12,
            |s| &mut s.smart_folder_exif_edits.aperture_min,
        ))
        .child(exif_input(
            "sf-exif-aperture-max",
            "Maximum aperture",
            "16",
            &exif_edits.aperture_max,
            12,
            |s| &mut s.smart_folder_exif_edits.aperture_max,
        ));
    let exif_focal_shutter = row()
        .key("sf-exif-focal-shutter-row")
        .w_full()
        .gap(5.0)
        .center_y()
        .child(text("mm").font(TYPE_MICRO).color(theme.text_tertiary))
        .child(exif_input(
            "sf-exif-focal-min",
            "Minimum focal length in mm",
            "24",
            &exif_edits.focal_min,
            12,
            |s| &mut s.smart_folder_exif_edits.focal_min,
        ))
        .child(exif_input(
            "sf-exif-focal-max",
            "Maximum focal length in mm",
            "200",
            &exif_edits.focal_max,
            12,
            |s| &mut s.smart_folder_exif_edits.focal_max,
        ))
        .child(text("Shutter").font(TYPE_MICRO).color(theme.text_tertiary))
        .child(exif_input(
            "sf-exif-shutter-min",
            "Minimum shutter speed in seconds",
            "1/1000",
            &exif_edits.shutter_min,
            16,
            |s| &mut s.smart_folder_exif_edits.shutter_min,
        ))
        .child(exif_input(
            "sf-exif-shutter-max",
            "Maximum shutter speed in seconds",
            "2s",
            &exif_edits.shutter_max,
            16,
            |s| &mut s.smart_folder_exif_edits.shutter_max,
        ));
    let exif_gps_row = row()
        .key("sf-exif-gps-row")
        .w_full()
        .gap(5.0)
        .center_y()
        .child(text("GPS").font(TYPE_MICRO).color(theme.text_tertiary))
        .child(rule_chip(
            "sf-exif-has-gps",
            "Has GPS",
            draft.extra.exif.has_gps == Some(true),
            theme,
            |s: &mut DesktopState| {
                let next = if s.smart_folder_draft.extra.exif.has_gps == Some(true) {
                    None
                } else {
                    Some(true)
                };
                s.smart_folder_exif_edits.has_gps = next;
                s.sync_smart_folder_exif_from_edits();
            },
        ))
        .child(rule_chip(
            "sf-exif-no-gps",
            "No GPS",
            draft.extra.exif.has_gps == Some(false),
            theme,
            |s: &mut DesktopState| {
                let next = if s.smart_folder_draft.extra.exif.has_gps == Some(false) {
                    None
                } else {
                    Some(false)
                };
                s.smart_folder_exif_edits.has_gps = next;
                s.sync_smart_folder_exif_from_edits();
            },
        ));

    let mut rules = col()
        .key("smart-folder-rules")
        .w_full()
        .padding(10.0)
        .gap(6.0)
        .radius(ui::RADIUS_SMALL)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .child(inc_tags_row)
        .child(add_inc_tag);
    if !draft.excluded_tags.is_empty() || !draft.exact_excluded_tags.is_empty() {
        rules = rules.child(exc_tags_row);
    }
    rules = rules
        .child(add_exc_tag)
        .child(kinds_row)
        .child(rating_flags);
    if !draft.extensions.is_empty() {
        rules = rules.child(ext_row);
    }
    rules
        .child(ext_and_query)
        .child(note_and_url)
        .child(exif_header)
        .child(exif_cam_lens)
        .child(exif_iso_ap)
        .child(exif_focal_shutter)
        .child(exif_gps_row)
}

fn smart_folder_panel(state: &DesktopState, theme: &PhoenixTheme, width: f32, window_h: f32) -> El {
    let lines = preset_summary_lines(&state.smart_folder_draft);
    let mut summary = col()
        .key("smart-folder-summary")
        .w_full()
        .padding(10.0)
        .gap(4.0)
        .radius(ui::RADIUS_SMALL)
        .fill(theme.surface)
        .border(1.0, theme.border);
    if lines.is_empty() {
        summary = summary.child(
            text("No filters are active, so this Smart Folder would show every item.")
                .key("smart-folder-summary-empty")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .w_full()
                .wrap(),
        );
    } else {
        for (index, line) in lines.into_iter().enumerate() {
            summary = summary.child(
                text(line)
                    .key(format!("smart-folder-summary-{index}"))
                    .font(TYPE_META)
                    .color(theme.text_primary),
            );
        }
    }

    let name_empty = state.smart_folder_draft_name.trim().is_empty();
    let name_field = row()
        .key("smart-folder-name-wrap")
        .w_full()
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(ui::RADIUS_SMALL)
        .fill(theme.surface)
        .border(1.0, theme.border)
        .child(
            text_input(&state.smart_folder_draft_edit, TYPE_CONTROL)
                .key("smart-folder-name")
                .single_line()
                .max_len(60)
                .h(24.0)
                .grow(1.0)
                .min_w(0.0)
                .align_y(Align::Center)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .autofocus()
                .label("Smart Folder name")
                .placeholder("Smart Folder name", theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .selection_color(with_alpha(theme.accent, 0.25))
                .on_edit(|s: &mut DesktopState| &mut s.smart_folder_draft_edit)
                .on_input_change(|s: &mut DesktopState, _tx| {
                    s.smart_folder_draft_name
                        .clone_from(&s.smart_folder_draft_edit.text);
                })
                .on_submit(|s: &mut DesktopState, _tx| save_smart_folder_draft(s)),
        );

    let is_editing = state.smart_folder_editing_id.is_some();
    let save_label = if is_editing {
        "Update Smart Folder"
    } else {
        "Save Smart Folder"
    };
    let mut save = modal_button(
        "smart-folder-save",
        save_label,
        true,
        theme,
        |s: &mut DesktopState, _tx: &mut Tx| save_smart_folder_draft(s),
    );
    if name_empty {
        save = save.opacity(0.5);
    }

    modal_panel(
        "smart-folder-editor",
        width,
        theme,
        close_smart_folder_editor,
    )
    .child(modal_header(
        "smart-folder-header",
        "smart-folder-header-close",
        &assets::SMART_FOLDER,
        if is_editing {
            "Edit Smart Folder"
        } else {
            "New Smart Folder"
        },
        theme,
        close_smart_folder_editor,
    ))
    .child(
        col()
            .key("smart-folder-body")
            .w_full()
            .padding(14.0)
            .gap(8.0)
            .max_h((window_h - MODAL_VERTICAL_CHROME).max(MIN_BODY_HEIGHT))
            .scroll(ScrollSpec::default())
            .child(section_label("Name", theme))
            .child(name_field)
            .child(section_label("Rules", theme))
            .child(rules_builder_section(state, theme))
            .child(section_label("Rule summary", theme))
            .child(summary)
            .children(saved_smart_folders_list(state, theme)),
    )
    .child(
        row()
            .key("smart-folder-actions")
            .w_full()
            .px(14.0)
            .py(FOOTER_PADDING_Y)
            .gap(ui::GAP_ROW)
            .center_y()
            .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
            .child(save)
            .child(el().grow(1.0))
            .child(modal_button(
                "smart-folder-cancel",
                "Cancel",
                false,
                theme,
                |s: &mut DesktopState, _tx: &mut Tx| close_smart_folder_editor(s),
            )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{Folder, FolderId};

    #[test]
    fn creates_and_updates_multi_condition_smart_folder_rules_with_undo() {
        let mut s = DesktopState::default();
        s.open_new_smart_folder_editor();
        s.smart_folder_draft_name = "Vector UI".to_string();
        s.smart_folder_draft_edit = TextEdit::new("Vector UI");
        s.smart_folder_draft.tags_any = true;
        s.smart_folder_tag_input = "icon, logo".to_string();
        s.smart_folder_exclude_tag_input = "draft".to_string();
        s.smart_folder_ext_input = ".SVG, png".to_string();
        s.smart_folder_draft.min_rating = Some(3);
        s.smart_folder_draft.extra.note_text = "hero".to_string();
        s.smart_folder_draft.extra.url_text = "figma.com".to_string();

        assert!(s.save_smart_folder_draft_preset());
        let saved = s.smart_folders.last().expect("saved preset").clone();
        assert_eq!(saved.name, "Vector UI");
        assert!(saved.tags_any);
        assert_eq!(saved.tags, vec!["icon", "logo"]);
        assert_eq!(saved.excluded_tags, vec!["draft"]);
        assert_eq!(saved.extensions, vec!["svg", "png"]);
        assert_eq!(saved.min_rating, Some(3));
        assert_eq!(saved.extra.note_text, "hero");
        assert_eq!(saved.extra.url_text, "figma.com");

        // Edit rules in place and verify Undo restores previous rules.
        s.open_edit_smart_folder(&saved.id);
        assert_eq!(
            s.smart_folder_editing_id.as_deref(),
            Some(saved.id.as_str())
        );
        s.smart_folder_draft.min_rating = Some(5);
        s.smart_folder_draft.tags_any = false;
        assert!(s.save_smart_folder_draft_preset());
        let edited = s.smart_folders.iter().find(|p| p.id == saved.id).unwrap();
        assert_eq!(edited.min_rating, Some(5));
        assert!(!edited.tags_any);

        assert!(s.undo_last_edit());
        let restored = s.smart_folders.iter().find(|p| p.id == saved.id).unwrap();
        assert_eq!(restored.min_rating, Some(3));
        assert!(restored.tags_any);
    }

    #[test]
    fn eagle_password_folder_locks_exclude_descendants_until_unlocked() {
        let mut s = DesktopState {
            folders: vec![
                Folder {
                    id: FolderId(1),
                    eagle_id: None,
                    parent_id: None,
                    name: "Client NDA".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 2,
                    item_count: 4,
                    eagle_extra_json: Some(
                        r#"{"password":"open-sesame","passwordTips":"Project code"}"#.into(),
                    ),
                },
                Folder {
                    id: FolderId(2),
                    eagle_id: None,
                    parent_id: Some(FolderId(1)),
                    name: "Deliverables".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 3,
                    eagle_extra_json: None,
                },
            ],
            ..DesktopState::default()
        };
        s.touch_folder_tree();

        assert!(s.is_folder_locked(FolderId(1)));
        assert!(s.is_folder_locked(FolderId(2)));
        assert_eq!(s.blocking_locked_folder(FolderId(2)), Some(FolderId(1)));
        assert_eq!(
            s.live_query().unwrap().extra.excluded_folders,
            vec![FolderId(1), FolderId(2)]
        );

        assert!(!s.try_unlock_folder(FolderId(2), "wrong"));
        assert!(s.folder_unlock_error.is_some());
        assert!(s.try_unlock_folder(FolderId(2), "open-sesame"));
        assert!(!s.is_folder_locked(FolderId(1)));
        assert!(!s.is_folder_locked(FolderId(2)));
        assert!(s.live_query().unwrap().extra.excluded_folders.is_empty());

        s.lock_folder_again(FolderId(1));
        assert!(s.is_folder_locked(FolderId(2)));
    }

    #[test]
    fn blank_name_sets_error_toast_and_does_not_save() {
        let mut s = DesktopState::default();
        s.open_new_smart_folder_editor();
        let before = s.smart_folders.len();
        s.smart_folder_draft_name = "   ".to_string();
        s.smart_folder_draft_edit = TextEdit::new("   ");

        assert!(!s.save_smart_folder_draft_preset());
        assert_eq!(s.smart_folders.len(), before);
        assert_eq!(
            s.status_toast.as_deref(),
            Some("Enter a name for this Smart Folder")
        );
    }

    #[test]
    fn saved_smart_folders_list_renders_more_than_six_presets_with_total_count() {
        let mut s = DesktopState {
            smart_folders: (0..8)
                .map(|i| SmartFolderPreset::new(format!("sf-{i}"), format!("Preset {i}")))
                .collect(),
            ..DesktopState::default()
        };
        s.open_new_smart_folder_editor();

        let view = |state: &DesktopState, cx: &mut Cx<DesktopState>| {
            let theme = PhoenixTheme::studio(true);
            smart_folder_editor_view(state, &theme, cx)
        };
        let mut rt = rune::Runtime::new(
            s,
            view,
            (900.0, 900.0),
            rune::Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);

        for i in 0..8 {
            assert!(
                rt.presented(&format!("smart-folder-saved-{i}")).is_some(),
                "expected preset row {i} to render without truncation"
            );
        }
        assert!(
            rt.elements()
                .into_iter()
                .any(|e| e.text.as_deref() == Some("Saved Smart Folders (8)")),
            "expected total count heading 'Saved Smart Folders (8)'"
        );
    }

    #[test]
    fn clear_rules_uses_two_step_confirmation_and_resets_on_cancel_edit_or_close() {
        let mut s = DesktopState::default();
        s.open_new_smart_folder_editor();
        s.smart_folder_draft_name = "Hero Assets".into();
        s.smart_folder_draft_edit = TextEdit::new("Hero Assets");
        s.smart_folder_draft.min_rating = Some(4);
        s.smart_folder_draft.favourites_only = true;
        s.smart_folder_draft.tags = vec!["hero".into()];

        let view = |state: &DesktopState, cx: &mut Cx<DesktopState>| {
            let theme = PhoenixTheme::studio(true);
            smart_folder_editor_view(state, &theme, cx)
        };
        let mut rt = rune::Runtime::new(
            s,
            view,
            (900.0, 900.0),
            rune::Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);

        let click = |rt: &mut rune::Runtime<DesktopState>, key: &str| {
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing key {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.0);
        };

        assert!(rt.presented("sf-clear-rules").is_some());
        assert!(rt.presented("sf-clear-rules-confirm").is_none());

        // 1. Single click arms confirmation without wiping any rules.
        click(&mut rt, "sf-clear-rules");
        assert!(rt.state.smart_folder_clear_confirm);
        assert_eq!(rt.state.smart_folder_draft.min_rating, Some(4));
        assert!(rt.state.smart_folder_draft.favourites_only);
        assert_eq!(rt.state.smart_folder_draft.tags, vec!["hero"]);
        assert!(rt.presented("sf-clear-rules-confirm").is_some());
        assert!(rt.presented("sf-clear-rules-cancel").is_some());

        // 2. Cancel disarms confirmation and preserves rules.
        click(&mut rt, "sf-clear-rules-cancel");
        assert!(!rt.state.smart_folder_clear_confirm);
        assert_eq!(rt.state.smart_folder_draft.min_rating, Some(4));

        // 3. Modifying any rule disarms confirmation automatically.
        click(&mut rt, "sf-clear-rules");
        assert!(rt.state.smart_folder_clear_confirm);
        click(&mut rt, "sf-flag-unseen");
        assert!(!rt.state.smart_folder_clear_confirm);
        assert!(rt.state.smart_folder_draft.unseen_only);

        // 4. Closing the modal resets confirmation state.
        click(&mut rt, "sf-clear-rules");
        assert!(rt.state.smart_folder_clear_confirm);
        close_smart_folder_editor(&mut rt.state);
        assert!(!rt.state.smart_folder_clear_confirm);

        // 5. Re-open and complete both clicks: rules clear while name stays intact.
        rt.state.smart_folder_editor_open = true;
        rt.invalidate();
        rt.frame(0.0);
        click(&mut rt, "sf-clear-rules");
        click(&mut rt, "sf-clear-rules-confirm");
        assert!(!rt.state.smart_folder_clear_confirm);
        assert_eq!(rt.state.smart_folder_draft_name, "Hero Assets");
        assert_eq!(rt.state.smart_folder_draft.min_rating, None);
        assert!(!rt.state.smart_folder_draft.favourites_only);
        assert!(!rt.state.smart_folder_draft.unseen_only);
        assert!(rt.state.smart_folder_draft.tags.is_empty());
    }

    #[test]
    fn fonts_chip_toggles_font_extensions_and_from_json_expands_font_kind() {
        let parsed = SmartFolderPreset::from_json(&serde_json::json!({
            "id": "sf-fonts",
            "name": "Fonts",
            "kinds": ["font"]
        }))
        .expect("parse font preset");
        assert!(parsed.kinds.is_empty());
        assert_eq!(
            parsed.extensions,
            vec!["ttf", "otf", "woff", "woff2", "ttc"]
        );
        assert!(
            preset_summary_lines(&parsed)
                .iter()
                .any(|l| l.contains("Fonts")),
            "summary should label font extension set as Fonts"
        );

        // Mixed kinds (["image", "font"]) and conflicting extensions ({kinds: ["font"],
        // extensions: ["png"]}) must return None rather than silently broadening results.
        assert!(
            SmartFolderPreset::from_json(&serde_json::json!({
                "id": "sf-bad-mix",
                "name": "Mixed",
                "kinds": ["image", "font"]
            }))
            .is_none(),
            "mixed image + font kinds must be rejected"
        );
        assert!(
            SmartFolderPreset::from_json(&serde_json::json!({
                "id": "sf-bad-conflict",
                "name": "Conflict",
                "kinds": ["font"],
                "extensions": ["png"]
            }))
            .is_none(),
            "conflicting font kind + non-font extensions must be rejected"
        );
        let narrowed = SmartFolderPreset::from_json(&serde_json::json!({
            "id": "sf-woff2",
            "name": "WOFF2 Only",
            "kinds": ["font"],
            "extensions": ["woff2", "png"]
        }))
        .expect("font intersection with at least one font ext succeeds");
        assert_eq!(narrowed.extensions, vec!["woff2"]);

        let mut s = DesktopState::default();
        s.open_new_smart_folder_editor();
        let view = |state: &DesktopState, cx: &mut Cx<DesktopState>| {
            let theme = PhoenixTheme::studio(true);
            smart_folder_editor_view(state, &theme, cx)
        };
        let mut rt = rune::Runtime::new(
            s,
            view,
            (900.0, 900.0),
            rune::Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);

        let (x, y) = rt.find("sf-kind-font").expect("sf-kind-font chip");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(
            rt.state.smart_folder_draft.extensions,
            vec!["ttf", "otf", "woff", "woff2", "ttc"]
        );

        // Second click toggles all font extensions back off.
        let (x, y) = rt.find("sf-kind-font").expect("sf-kind-font chip");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(rt.state.smart_folder_draft.extensions.is_empty());

        // A media kind and Fonts replace each other: together they could never match an item.
        for (chip, kinds, fonts) in [
            ("sf-kind-image", 1, 0),
            ("sf-kind-font", 0, 5),
            ("sf-kind-video", 1, 0),
        ] {
            let (x, y) = rt.find(chip).expect("kind chip");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.0);
            assert_eq!(rt.state.smart_folder_draft.kinds.len(), kinds, "{chip}");
            assert_eq!(
                rt.state.smart_folder_draft.extensions.len(),
                fonts,
                "{chip}"
            );
        }
    }

    #[test]
    fn smart_folder_editor_adds_edits_and_clears_exif_rules_round_trip() {
        let mut s = DesktopState::default();
        s.open_new_smart_folder_editor();
        s.smart_folder_draft_name = "Sony Portraits".into();
        s.smart_folder_draft_edit = TextEdit::new("Sony Portraits");
        s.smart_folder_exif_edits.camera = TextEdit::new("SONY ILCE-7M4");
        s.smart_folder_exif_edits.lens = TextEdit::new("50mm");
        s.smart_folder_exif_edits.iso_min = TextEdit::new("100");
        s.smart_folder_exif_edits.iso_max = TextEdit::new("1600");
        s.smart_folder_exif_edits.aperture_min = TextEdit::new("f/1.4");
        s.smart_folder_exif_edits.aperture_max = TextEdit::new("2.8");
        s.smart_folder_exif_edits.focal_min = TextEdit::new("35mm");
        s.smart_folder_exif_edits.focal_max = TextEdit::new("85");
        s.smart_folder_exif_edits.shutter_min = TextEdit::new("1/1000");
        s.smart_folder_exif_edits.shutter_max = TextEdit::new("1/125 s");
        s.sync_smart_folder_exif_from_edits();

        assert_eq!(s.smart_folder_draft.extra.exif.camera_text, "SONY ILCE-7M4");
        assert_eq!(s.smart_folder_draft.extra.exif.lens_text, "50mm");
        assert_eq!(s.smart_folder_draft.extra.exif.iso.min, Some(100));
        assert_eq!(s.smart_folder_draft.extra.exif.iso.max, Some(1600));
        assert!((s.smart_folder_draft.extra.exif.aperture.min.unwrap() - 1.4).abs() < 1e-6);
        assert!((s.smart_folder_draft.extra.exif.aperture.max.unwrap() - 2.8).abs() < 1e-6);
        assert!((s.smart_folder_draft.extra.exif.focal_length_mm.min.unwrap() - 35.0).abs() < 1e-6);
        assert!((s.smart_folder_draft.extra.exif.focal_length_mm.max.unwrap() - 85.0).abs() < 1e-6);
        assert!((s.smart_folder_draft.extra.exif.exposure_secs.min.unwrap() - 0.001).abs() < 1e-6);
        assert!((s.smart_folder_draft.extra.exif.exposure_secs.max.unwrap() - 0.008).abs() < 1e-6);

        // Save, then reopen via `open_edit_smart_folder` and verify every EXIF input repopulates.
        assert!(s.save_smart_folder_draft_preset());
        let saved_id = s.smart_folders.last().expect("saved").id.clone();
        s.open_edit_smart_folder(&saved_id);
        assert_eq!(s.smart_folder_exif_edits.camera.text, "SONY ILCE-7M4");
        assert_eq!(s.smart_folder_exif_edits.lens.text, "50mm");
        assert_eq!(s.smart_folder_exif_edits.iso_min.text, "100");
        assert_eq!(s.smart_folder_exif_edits.iso_max.text, "1600");
        assert_eq!(s.smart_folder_exif_edits.aperture_min.text, "1.4");
        assert_eq!(s.smart_folder_exif_edits.aperture_max.text, "2.8");
        assert_eq!(s.smart_folder_exif_edits.focal_min.text, "35");
        assert_eq!(s.smart_folder_exif_edits.focal_max.text, "85");
        assert_eq!(s.smart_folder_exif_edits.shutter_min.text, "1/1000");
        assert_eq!(s.smart_folder_exif_edits.shutter_max.text, "1/125");

        // Render modal at 1280×720 and verify EXIF inputs and Clear EXIF button mount inside bounds.
        let view = |state: &DesktopState, cx: &mut Cx<DesktopState>| {
            let theme = PhoenixTheme::studio(true);
            smart_folder_editor_view(state, &theme, cx)
        };
        let mut rt = rune::Runtime::new(
            s,
            view,
            (1280.0, 720.0),
            rune::Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);
        for key in [
            "sf-exif-camera-input",
            "sf-exif-lens-input",
            "sf-exif-iso-min",
            "sf-exif-iso-max",
            "sf-exif-aperture-min",
            "sf-exif-aperture-max",
            "sf-exif-focal-min",
            "sf-exif-focal-max",
            "sf-exif-shutter-min",
            "sf-exif-shutter-max",
            "sf-exif-has-gps",
            "sf-exif-no-gps",
            "sf-exif-clear",
        ] {
            assert!(rt.presented(key).is_some(), "expected {key} to mount");
        }
        rt.state.smart_folder_exif_edits.has_gps = Some(true);
        rt.state.smart_folder_exif_edits.gps_bbox =
            phoenix_core::GeoBbox::new(35.0, 139.0, 36.0, 140.0);
        rt.state.sync_smart_folder_exif_from_edits();
        let summary = preset_summary_lines(&rt.state.smart_folder_draft);
        assert!(
            summary.iter().any(|l| l == "Has GPS location"),
            "{summary:?}"
        );
        assert!(
            summary.iter().any(|l| l.starts_with("GPS area:")),
            "{summary:?}"
        );

        rt.state.clear_smart_folder_draft_exif();
        assert!(rt.state.smart_folder_draft.extra.exif.is_empty());
        assert!(rt.state.smart_folder_exif_edits.camera.text.is_empty());
        assert_eq!(rt.state.smart_folder_exif_edits.has_gps, None);
        assert_eq!(rt.state.smart_folder_exif_edits.gps_bbox, None);
    }

    #[test]
    fn smart_folder_editor_manages_exact_include_and_exclude_tags_round_trip() {
        let mut s = DesktopState::default();
        s.open_new_smart_folder_editor();
        s.smart_folder_draft_name = "Exact Lighting".into();
        s.smart_folder_draft_edit = TextEdit::new("Exact Lighting");
        s.smart_folder_draft.tags_any = true;

        // Add recursive tag + exact tag via direct exact helper and `=` prefix.
        s.smart_folder_tag_input = "Studio".into();
        s.commit_smart_folder_draft_tag();
        s.smart_folder_tag_input = "Lighting".into();
        s.commit_smart_folder_draft_exact_tag();
        assert_eq!(s.smart_folder_draft.tags, vec!["Studio"]);
        assert_eq!(s.smart_folder_draft.exact_tags, vec!["Lighting"]);
        assert!(
            !s.smart_folder_draft.tags_any,
            "adding an exact include must enforce ALL mode"
        );

        // Add excluded recursive tag + exact excluded tag via `=` prefix.
        s.smart_folder_exclude_tag_input = "Draft, =Sketch".into();
        s.commit_smart_folder_draft_exclude_tag();
        assert_eq!(s.smart_folder_draft.excluded_tags, vec!["Draft"]);
        assert_eq!(s.smart_folder_draft.exact_excluded_tags, vec!["Sketch"]);

        // Summary lines use plain-language `(exact)` labels.
        let summary = preset_summary_lines(&s.smart_folder_draft);
        assert!(summary.iter().any(|l| l == "Exact tags: #Lighting (exact)"));
        assert!(
            summary
                .iter()
                .any(|l| l == "Exclude exact tags: −#Sketch (exact)")
        );

        // Toggle recursive <-> exact in place for both include and exclude tags.
        s.toggle_smart_folder_draft_tag_exact("Studio");
        assert!(s.smart_folder_draft.tags.is_empty());
        assert_eq!(s.smart_folder_draft.exact_tags, vec!["Lighting", "Studio"]);
        s.toggle_smart_folder_draft_tag_exact("Lighting");
        assert_eq!(s.smart_folder_draft.tags, vec!["Lighting"]);
        assert_eq!(s.smart_folder_draft.exact_tags, vec!["Studio"]);

        s.toggle_smart_folder_draft_exclude_tag_exact("Draft");
        assert!(s.smart_folder_draft.excluded_tags.is_empty());
        assert_eq!(
            s.smart_folder_draft.exact_excluded_tags,
            vec!["Sketch", "Draft"]
        );

        // Save, reopen, and verify exact tags survive intact and mount in the editor UI.
        assert!(s.save_smart_folder_draft_preset());
        let saved_id = s.smart_folders.last().expect("saved").id.clone();
        s.open_edit_smart_folder(&saved_id);
        assert_eq!(s.smart_folder_draft.tags, vec!["Lighting"]);
        assert_eq!(s.smart_folder_draft.exact_tags, vec!["Studio"]);
        assert_eq!(
            s.smart_folder_draft.exact_excluded_tags,
            vec!["Sketch", "Draft"]
        );

        let view = |state: &DesktopState, cx: &mut Cx<DesktopState>| {
            let theme = PhoenixTheme::studio(true);
            smart_folder_editor_view(state, &theme, cx)
        };
        let mut rt = rune::Runtime::new(
            s,
            view,
            (1280.0, 720.0),
            rune::Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);
        for key in [
            "sf-inc-tag-0",
            "sf-inc-tag-0-exact",
            "sf-inc-exact-tag-0",
            "sf-inc-exact-tag-0-exact",
            "sf-add-exact-tag-btn",
            "sf-exc-exact-tag-0",
            "sf-exc-exact-tag-0-exact",
            "sf-exc-exact-tag-btn",
        ] {
            assert!(rt.presented(key).is_some(), "expected {key} to mount");
        }
    }

    #[test]
    fn legacy_smart_folder_with_any_and_exact_tags_normalizes_and_formats_plain_language() {
        let mut s = DesktopState::default();
        s.tag_catalog.insert(
            phoenix_core::TagId(1),
            crate::state::TagDisplayInfo {
                name: "Studio".to_string(),
                group: String::new(),
            },
        );
        s.tag_catalog.insert(
            phoenix_core::TagId(2),
            crate::state::TagDisplayInfo {
                name: "Rim".to_string(),
                group: String::new(),
            },
        );
        s.tag_catalog.insert(
            phoenix_core::TagId(3),
            crate::state::TagDisplayInfo {
                name: "Lighting".to_string(),
                group: String::new(),
            },
        );
        s.tag_catalog.insert(
            phoenix_core::TagId(4),
            crate::state::TagDisplayInfo {
                name: "Draft".to_string(),
                group: String::new(),
            },
        );

        let mut legacy = SmartFolderPreset::new("sf-legacy", "Legacy Mixed");
        legacy.tags = vec!["Studio".into(), "Rim".into()];
        legacy.exact_tags = vec!["Lighting".into()];
        legacy.exact_excluded_tags = vec!["Draft".into()];
        legacy.tags_any = true;

        // Even before loading, summary helpers never show `ANY` or `=#` when exact_tags exist.
        let summary_text = legacy.summary();
        assert!(
            !summary_text.contains("=#") && !summary_text.contains("any of"),
            "unexpected summary: {summary_text}"
        );
        assert!(
            summary_text.contains("#Lighting (exact)"),
            "missing exact include label: {summary_text}"
        );
        assert!(
            summary_text.contains("−#Draft (exact)"),
            "missing exact exclude label: {summary_text}"
        );
        let lines = preset_summary_lines(&legacy);
        assert!(
            lines.iter().any(|l| l == "Tags (ALL): #Studio, #Rim"),
            "{lines:?}"
        );

        // Applying the legacy preset normalizes `filter_ui.tag_any` to false.
        s.smart_folders = vec![legacy];
        s.apply_smart_folder("sf-legacy");
        assert!(!s.filter_ui.tag_any);

        // Loading into the editor normalizes `tags_any` to false so removing the exact tag
        // keeps `Match ALL` instead of silently flipping back to `Match ANY`.
        s.open_edit_smart_folder("sf-legacy");
        assert!(!s.smart_folder_draft.tags_any);
        s.smart_folder_draft.exact_tags.clear();
        assert!(!s.smart_folder_draft.tags_any);

        // Saving a draft whose exact_tags are non-empty also enforces `tags_any = false`.
        s.smart_folder_draft.exact_tags = vec!["Lighting".into()];
        s.smart_folder_draft.tags_any = true;
        assert!(s.save_smart_folder_draft_preset());
        let saved = s
            .smart_folders
            .iter()
            .find(|p| p.id == "sf-legacy")
            .expect("saved");
        assert!(!saved.tags_any);
    }
}
