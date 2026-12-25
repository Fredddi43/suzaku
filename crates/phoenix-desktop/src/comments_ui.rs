//! Item comments in Suzaku Desktop: notes pinned to a region of an image, a moment of a video,
//! or the whole item (the same comments Eagle keeps per item; see `phoenix_core::comment`).
//!
//! * The Info panel lists the selected item's comments: click one to select it (a time comment
//!   also seeks the open clip there), click it again to edit its text, × deletes it, and the
//!   field below adds a new one.
//! * In the viewer, region comments are drawn as boxes over the picture (click to select). The
//!   pin button in the viewer's tool bar starts drawing a new region: drag a box, then type the
//!   comment in the Info panel. Regions are shown while the picture has no rotate/flip/crop
//!   edit, because they are stored in the original picture's pixels.
//! * The video seek bar carries a pin for every time comment; pressing near one seeks exactly
//!   to it.
//!
//! Every change is one Undo step ([`crate::undo::Edit::Comment`]) and is written through
//! [`crate::library::LiveLibrary::set_comment`], which marks the item for Sync to Eagle.

use phoenix_core::{CommentAnchor, ItemComment, ItemId, MediaKind};
use phoenix_protocol::ItemSummary;
use rune::{Align, Cursor, Drag, El, Phase, TextEdit, Tx, col, el, icon, row, text, text_input};

use crate::assets;
use crate::state::DesktopState;
use crate::theme::{
    PhoenixTheme, TYPE_CONTROL, TYPE_MICRO_CONTROL, TYPE_MICRO_SEMIBOLD, TYPE_PROP_VALUE, rgba,
};
use crate::undo::Edit;

/// Key of the Info panel's "new comment" field (focused after a region is drawn).
pub const NEW_COMMENT_INPUT: &str = "inspector-comment-new";
/// How far (in points) a press on the seek bar may be from a comment pin and still land on it.
pub const PIN_SNAP: f32 = 6.0;
/// A drawn box smaller than this share of the picture on either side is a stray click.
const MIN_REGION_SHARE: f32 = 0.01;

/// A box being drawn on item `0`: normalized start and current corner.
pub type DrawDrag = (ItemId, (f32, f32), (f32, f32));

/// The desktop's comment editing state.
#[derive(Debug, Clone, Default)]
pub struct CommentsUi {
    /// Item that `new_edit` and transient comment UI state belong to.
    pub draft_item: Option<ItemId>,
    /// Text of the "new comment" field.
    pub new_edit: TextEdit,
    /// The comment whose text is being edited, and the edit buffer.
    pub editing: Option<(ItemId, String)>,
    pub edit: TextEdit,
    /// The selected comment (highlighted in the list and on the picture).
    pub selected: Option<(ItemId, String)>,
    /// The viewer's next drag draws a region.
    pub drawing: bool,
    /// A box being drawn: item and normalized start / current corner.
    pub drag: Option<DrawDrag>,
    /// Where the next new comment goes (a drawn region or a pinned time), until it is saved.
    pub pending: Option<(ItemId, CommentAnchor)>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `m:ss` (or `h:mm:ss`) for a comment time.
pub fn format_seconds(seconds: f64) -> String {
    let total = seconds.max(0.0).floor() as u64;
    let (h, m, s) = (total / 3600, (total / 60) % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// A region in source pixels from two normalized corners of a box drawn on a `w`×`h` picture.
/// `None` for a picture of unknown size or a box too small to mean anything.
pub fn region_from_norm(a: (f32, f32), b: (f32, f32), w: u32, h: u32) -> Option<CommentAnchor> {
    if w == 0 || h == 0 {
        return None;
    }
    let clamp = |v: f32| v.clamp(0.0, 1.0);
    let (x0, x1) = (clamp(a.0.min(b.0)), clamp(a.0.max(b.0)));
    let (y0, y1) = (clamp(a.1.min(b.1)), clamp(a.1.max(b.1)));
    if x1 - x0 < MIN_REGION_SHARE || y1 - y0 < MIN_REGION_SHARE {
        return None;
    }
    // Whole pixels, as Eagle writes them.
    let x = (f64::from(x0) * f64::from(w)).round();
    let y = (f64::from(y0) * f64::from(h)).round();
    let right = (f64::from(x1) * f64::from(w)).round();
    let bottom = (f64::from(y1) * f64::from(h)).round();
    Some(CommentAnchor::Region {
        x,
        y,
        width: (right - x).max(1.0),
        height: (bottom - y).max(1.0),
    })
}

/// A region as `(x, y, w, h)` shares of a `w`×`h` picture, clipped to it.
pub fn region_norm(anchor: &CommentAnchor, w: u32, h: u32) -> Option<(f32, f32, f32, f32)> {
    let CommentAnchor::Region {
        x,
        y,
        width,
        height,
    } = *anchor
    else {
        return None;
    };
    if w == 0 || h == 0 {
        return None;
    }
    let (fw, fh) = (f64::from(w), f64::from(h));
    let nx = (x / fw).clamp(0.0, 1.0);
    let ny = (y / fh).clamp(0.0, 1.0);
    let nw = (width / fw).clamp(0.0, 1.0 - nx);
    let nh = (height / fh).clamp(0.0, 1.0 - ny);
    (nw > 0.0 && nh > 0.0).then_some((nx as f32, ny as f32, nw as f32, nh as f32))
}

/// The time comment a press at `x` of a `width`-point seek bar lands on, as milliseconds.
pub fn snap_to_pin(x: f32, width: f32, pins_ms: &[u64], duration_ms: u64) -> Option<u64> {
    if width.is_nan() || width <= 0.0 || duration_ms == 0 {
        return None;
    }
    pins_ms
        .iter()
        .map(|&ms| {
            let px = (ms.min(duration_ms) as f32 / duration_ms as f32) * width;
            ((px - x).abs(), ms)
        })
        .filter(|(distance, _)| *distance <= PIN_SNAP)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, ms)| ms)
}

fn anchor_label(anchor: &CommentAnchor) -> String {
    match anchor {
        CommentAnchor::Item => "Note".to_string(),
        CommentAnchor::Region { .. } => "Region".to_string(),
        CommentAnchor::Time { seconds } => format_seconds(*seconds),
    }
}

impl DesktopState {
    /// The loaded comments of `item` (those of the selected item; empty for any other).
    pub fn item_comments(&self, item: ItemId) -> &[ItemComment] {
        match (&self.selected_item_detail, &self.inspector_extra) {
            (Some(detail), Some(extra)) if detail.id == item => &extra.comments,
            _ => &[],
        }
    }

    /// The comment as stored now: from the library when one is open, else what is loaded.
    fn stored_comment(&self, item: ItemId, comment_id: &str) -> Option<ItemComment> {
        match &self.live_library {
            Some(lib) => lib
                .comments(item)
                .ok()?
                .into_iter()
                .find(|c| c.id == comment_id),
            None => self
                .item_comments(item)
                .iter()
                .find(|c| c.id == comment_id)
                .cloned(),
        }
    }

    /// Writes one comment (or deletes it) and updates what the panel and viewer show. Every
    /// route (edit, Undo, Redo) lands here.
    pub(crate) fn exec_comment_edit(
        &mut self,
        item: ItemId,
        comment_id: &str,
        value: Option<&ItemComment>,
    ) -> bool {
        if !self.persist(|lib| lib.set_comment(item, comment_id, value)) {
            return false;
        }
        let shown = self
            .selected_item_detail
            .as_ref()
            .is_some_and(|detail| detail.id == item);
        if shown && let Some(extra) = self.inspector_extra.as_mut() {
            let list = &mut extra.comments;
            match (list.iter().position(|c| c.id == comment_id), value) {
                (Some(at), Some(value)) => list[at] = value.clone(),
                (None, Some(value)) => list.push(value.clone()),
                (Some(at), None) => {
                    list.remove(at);
                }
                (None, None) => {}
            }
        }
        if value.is_none() {
            let gone = |slot: &Option<(ItemId, String)>| {
                slot.as_ref()
                    .is_some_and(|(i, id)| *i == item && id == comment_id)
            };
            if gone(&self.comments.selected) {
                self.comments.selected = None;
            }
            if gone(&self.comments.editing) {
                self.comments.editing = None;
            }
        }
        true
    }

    /// Sets comment `comment_id` of `item` to `new` (`None` deletes it) as one Undo step.
    pub fn record_comment(
        &mut self,
        item: ItemId,
        comment_id: &str,
        new: Option<ItemComment>,
        label: &str,
    ) -> bool {
        if self.reject_if_item_edit_blocked("edit comments") {
            return false;
        }
        let old = self.stored_comment(item, comment_id);
        if let Some(comment) = &new
            && let Err(error) = comment.validate_edit(old.as_ref().map(|c| c.text.as_str()))
        {
            self.status_toast = Some(format!("Could not save the comment: {error}"));
            return false;
        }
        if old == new {
            return true;
        }
        let redo = Edit::Comment {
            item,
            comment_id: comment_id.to_string(),
            value: new.map(Box::new),
        };
        if !self.exec_edit(&redo) {
            return false;
        }
        let undo = Edit::Comment {
            item,
            comment_id: comment_id.to_string(),
            value: old.map(Box::new),
        };
        self.record_undo(label, undo, redo);
        true
    }

    /// Adds a comment to `item` at `anchor`. Empty text is refused.
    pub fn add_item_comment(&mut self, item: ItemId, anchor: CommentAnchor, text: &str) -> bool {
        let text = text.trim();
        if text.is_empty() {
            self.status_toast = Some("Type the comment first".to_string());
            return false;
        }
        let now = now_ms();
        let comment = ItemComment {
            id: phoenix_db::comments::new_comment_id(now),
            item_id: item,
            anchor,
            text: text.to_string(),
            created_at_ms: now,
            modified_at_ms: now,
            eagle_extra_json: None,
        };
        let id = comment.id.clone();
        if !self.record_comment(item, &id, Some(comment), "Comment") {
            return false;
        }
        self.comments.selected = Some((item, id));
        true
    }

    /// Changes the text of one comment. Clearing it is refused: × deletes a comment.
    pub fn edit_item_comment_text(&mut self, item: ItemId, comment_id: &str, text: &str) -> bool {
        let text = text.trim();
        if text.is_empty() {
            self.status_toast = Some("A comment needs text — use × to delete it".to_string());
            return false;
        }
        let Some(mut comment) = self.stored_comment(item, comment_id) else {
            return false;
        };
        if comment.text == text {
            return true;
        }
        comment.text = text.to_string();
        comment.modified_at_ms = now_ms().max(comment.modified_at_ms);
        self.record_comment(item, comment_id, Some(comment), "Edit comment")
    }

    /// Deletes one comment.
    pub fn delete_item_comment(&mut self, item: ItemId, comment_id: &str) -> bool {
        self.record_comment(item, comment_id, None, "Delete comment")
    }

    /// Saves the "new comment" field: at the drawn region or pinned time, else on the item.
    pub fn submit_new_comment(&mut self, item: ItemId) -> bool {
        let anchor = match &self.comments.pending {
            Some((pending_item, anchor)) if *pending_item == item => *anchor,
            _ => CommentAnchor::Item,
        };
        let text = self.comments.new_edit.text.clone();
        if !self.add_item_comment(item, anchor, &text) {
            return false;
        }
        self.comments.new_edit = TextEdit::default();
        self.comments.pending = None;
        true
    }

    /// Starts (or stops) drawing a region on the viewer's picture.
    pub fn toggle_comment_drawing(&mut self) {
        if self.comment_region_target().is_none() {
            self.comments.drawing = false;
            self.status_toast = Some(
                "Region comments need an image without rotate, flip or crop edits".to_string(),
            );
            return;
        };
        self.comments.drawing = !self.comments.drawing;
        self.comments.drag = None;
        self.viewer_edit.eyedropper = false;
        self.status_toast = Some(if self.comments.drawing {
            "Drag a box on the picture for the comment (Esc to stop)".to_string()
        } else {
            "Region drawing off".to_string()
        });
    }

    /// The viewer image a region can be drawn on: an image shown without image edits (regions
    /// are in the original picture's pixels) and with a known size.
    pub fn comment_region_target(&self) -> Option<ItemSummary> {
        let item = self.store.get_by_id(self.selected_item?)?;
        let ok = self.viewer_open
            && item.kind == MediaKind::Image
            && item.width > 0
            && item.height > 0
            && self.item_edit(item.id).is_identity();
        ok.then(|| item.clone())
    }

    /// Pins the next new comment to where the viewer's clip is playing now.
    pub fn pin_comment_to_current_time(&mut self, tx: &mut Tx) {
        let Some(item) = self
            .selected_item
            .and_then(|id| self.store.get_by_id(id))
            .filter(|item| item.kind == MediaKind::Video)
            .cloned()
        else {
            return;
        };
        let ms = crate::viewer::video_position_ms(self, &item);
        self.comments.pending = Some((
            item.id,
            CommentAnchor::Time {
                seconds: ms as f64 / 1000.0,
            },
        ));
        self.viewer_inspector_open = true;
        tx.focus_when_shown(NEW_COMMENT_INPUT, false);
    }

    /// Selects a comment; a time comment also seeks the open clip to it.
    pub fn select_comment(&mut self, item: ItemId, comment_id: &str) {
        self.comments.selected = Some((item, comment_id.to_string()));
        let Some(seconds) = self
            .item_comments(item)
            .iter()
            .find(|c| c.id == comment_id)
            .and_then(|c| match c.anchor {
                CommentAnchor::Time { seconds } => Some(seconds),
                _ => None,
            })
        else {
            return;
        };
        if self.viewer_open
            && let Some(summary) = self
                .store
                .get_by_id(item)
                .filter(|s| s.kind == MediaKind::Video)
                .cloned()
        {
            crate::viewer::seek_video_to(self, &summary, (seconds * 1000.0).round() as u64);
        }
    }

    /// Clears transient comment drafts, inline edits, selection and region-drawing state
    /// whenever the selected item changes so notes never leak onto another item.
    pub fn sync_comment_selection(&mut self) {
        if self.comments.draft_item == self.selected_item {
            return;
        }
        self.comments = CommentsUi {
            draft_item: self.selected_item,
            ..CommentsUi::default()
        };
    }

    /// Clears viewer-only comment drawing and pending anchors when closing the viewer.
    pub fn clear_comment_viewer_state(&mut self) {
        self.comments.drawing = false;
        self.comments.drag = None;
        if matches!(
            self.comments.pending,
            Some((_, CommentAnchor::Region { .. } | CommentAnchor::Time { .. }))
        ) {
            self.comments.pending = None;
        }
    }

    /// Esc while drawing, editing inline, or with a region waiting for its text cancels it.
    pub fn cancel_comment_drawing(&mut self) -> bool {
        if self.comments.editing.is_some() {
            self.comments.editing = None;
            return true;
        }
        if self.comments.drawing || self.comments.drag.is_some() || self.comments.pending.is_some()
        {
            self.comments.drawing = false;
            self.comments.drag = None;
            self.comments.pending = None;
            return true;
        }
        false
    }

    /// The time comments of `item` as `(ms, text, selected)` pins for the seek bar.
    pub fn comment_time_pins(&self, item: ItemId) -> Vec<(u64, String, bool)> {
        self.item_comments(item)
            .iter()
            .filter_map(|c| match c.anchor {
                CommentAnchor::Time { seconds } => Some((
                    (seconds * 1000.0).round() as u64,
                    c.text.clone(),
                    self.comments
                        .selected
                        .as_ref()
                        .is_some_and(|(i, id)| *i == item && *id == c.id),
                )),
                _ => None,
            })
            .collect()
    }
}

// ── Viewer: region boxes and drawing ───────────────────────────────────────────────────────

/// A full-size layer holding one box at `(x, y, w, h)` (shares of the picture).
fn box_layer(key: String, rect: (f32, f32, f32, f32), boxed: El) -> El {
    let (x, y, w, h) = rect;
    let right = (1.0 - x - w).max(0.0);
    let bottom = (1.0 - y - h).max(0.0);
    col()
        .key(key)
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .child(el().w_full().grow(y))
        .child(
            row()
                .w_full()
                .grow(h)
                .child(el().h_full().grow(x))
                .child(boxed.grow(w).h_full().min_w(0.0))
                .child(el().h_full().grow(right)),
        )
        .child(el().w_full().grow(bottom))
}

/// Region comment boxes (and the box being drawn) over the viewer's picture, plus the drawing
/// layer while drawing is on. Empty when regions cannot be shown on this item.
pub fn viewer_regions(state: &DesktopState, item: &ItemSummary, theme: &PhoenixTheme) -> Vec<El> {
    let Some(target) = state.comment_region_target().filter(|t| t.id == item.id) else {
        return Vec::new();
    };
    if state.active_crop().is_some() {
        return Vec::new();
    }
    let (w, h) = (target.width, target.height);
    let mut layers = Vec::new();
    for comment in state.item_comments(item.id) {
        let Some(rect) = region_norm(&comment.anchor, w, h) else {
            continue;
        };
        let selected = state
            .comments
            .selected
            .as_ref()
            .is_some_and(|(i, id)| *i == item.id && *id == comment.id);
        let item_id = item.id;
        let comment_id = comment.id.clone();
        let mut boxed = el()
            .key(format!("viewer-comment-region-{}", comment.id))
            .role("button")
            .label(format!("Region comment: {}", comment.text))
            .help(comment.text.clone())
            .border(
                if selected { 2.0 } else { 1.5 },
                if selected {
                    theme.accent
                } else {
                    rgba(255, 255, 255, 0.85)
                },
            )
            .fill(if selected {
                theme.accent.alpha(0.12)
            } else {
                rgba(0, 0, 0, 0.0)
            })
            .on_press(move |s: &mut DesktopState| {
                s.select_comment(item_id, &comment_id);
                s.viewer_inspector_open = true;
            });
        if selected {
            boxed = boxed.child(
                el().pin(Some(0.0), Some(0.0), None, None)
                    .max_w(240.0)
                    .px(6.0)
                    .py(2.0)
                    .fill(rgba(0, 0, 0, 0.72))
                    .child(
                        text(comment.text.clone())
                            .font(TYPE_MICRO_CONTROL)
                            .color(rgba(255, 255, 255, 1.0))
                            .truncate(),
                    ),
            );
        }
        layers.push(box_layer(
            format!("viewer-comment-layer-{}", comment.id),
            rect,
            boxed,
        ));
    }
    let drawn = match (&state.comments.drag, &state.comments.pending) {
        (Some((i, a, b)), _) if *i == item.id => region_from_norm(*a, *b, w, h),
        (_, Some((i, anchor))) if *i == item.id => Some(*anchor),
        _ => None,
    };
    if let Some(rect) = drawn.as_ref().and_then(|a| region_norm(a, w, h)) {
        layers.push(box_layer(
            "viewer-comment-draft-layer".to_string(),
            rect,
            el().key("viewer-comment-draft")
                .border(2.0, theme.accent)
                .fill(theme.accent.alpha(0.18)),
        ));
    }
    if state.comments.drawing {
        let item_id = item.id;
        layers.push(
            el().key("viewer-comment-draw")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .cursor(Cursor::Crosshair)
                .on_drag(move |s: &mut DesktopState, drag: &mut Drag, tx: &mut Tx| {
                    draw_drag(s, item_id, drag, tx);
                }),
        );
    }
    layers
}

/// The drawing gesture: press starts a box, moving sizes it, release keeps it as the pending
/// region and puts the cursor in the Info panel's comment field.
fn draw_drag(state: &mut DesktopState, item: ItemId, drag: &mut Drag, tx: &mut Tx) {
    if drag.w <= 0.0 || drag.h <= 0.0 {
        return;
    }
    let at = (drag.x / drag.w, drag.y / drag.h);
    match drag.phase {
        Phase::Down => state.comments.drag = Some((item, at, at)),
        Phase::Move => {
            if let Some((i, _, end)) = state.comments.drag.as_mut()
                && *i == item
            {
                *end = at;
            }
        }
        Phase::Up => {
            let Some((i, start, _)) = state.comments.drag.take() else {
                return;
            };
            if drag.cancelled() || i != item {
                return;
            }
            let Some(target) = state.comment_region_target().filter(|t| t.id == item) else {
                return;
            };
            if let Some(anchor) = region_from_norm(start, at, target.width, target.height) {
                state.comments.pending = Some((item, anchor));
                state.comments.drawing = false;
                state.viewer_inspector_open = true;
                tx.focus_when_shown(NEW_COMMENT_INPUT, false);
            }
        }
    }
}

// ── Info panel ─────────────────────────────────────────────────────────────────────────────

fn small_button(
    key: String,
    label: String,
    glyph: &'static rune::Icon,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    small_toggle_button(key, label, glyph, false, theme, on_press)
}

fn small_toggle_button(
    key: String,
    label: String,
    glyph: &'static rune::Icon,
    active: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState, &mut Tx) + 'static,
) -> El {
    let mut btn = el()
        .key(key)
        .size(22.0, 22.0)
        .radius(4.0)
        .center()
        .role("button")
        .label(label.clone())
        .help(label)
        .focusable(true)
        .hover_fill(if active {
            theme.accent.alpha(0.24)
        } else {
            theme.hover
        })
        .on_press_tx(on_press)
        .child(icon(glyph, 13.0).color(if active {
            theme.accent
        } else {
            theme.text_secondary
        }));
    if active {
        btn = btn.fill(theme.accent.alpha(0.18));
    }
    btn
}

fn comment_row(
    item: ItemId,
    comment: &ItemComment,
    state: &DesktopState,
    theme: &PhoenixTheme,
) -> El {
    let selected = state
        .comments
        .selected
        .as_ref()
        .is_some_and(|(i, id)| *i == item && *id == comment.id);
    let editing = state
        .comments
        .editing
        .as_ref()
        .is_some_and(|(i, id)| *i == item && *id == comment.id);
    let id = comment.id.clone();
    let chip = el()
        .px(5.0)
        .h(18.0)
        .radius(3.0)
        .center()
        .fill(theme.ctl)
        .child(
            text(anchor_label(&comment.anchor))
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.text_secondary),
        );
    let body = if editing {
        let save_id = id.clone();
        let blur_id = id.clone();
        text_input(&state.comments.edit, TYPE_CONTROL)
            .key(format!("inspector-comment-edit-{id}"))
            .single_line()
            .max_len(phoenix_core::comment::MAX_COMMENT_CHARS)
            .h(24.0)
            .grow(1.0)
            .min_w(0.0)
            .align_y(Align::Center)
            .fill(theme.ctl)
            .radius(4.0)
            .px(6.0)
            .focusable(true)
            .label("Comment text")
            .color(theme.text_primary)
            .caret_color(theme.accent)
            .selection_color(theme.accent.alpha(0.25))
            .on_edit(|s: &mut DesktopState| &mut s.comments.edit)
            .on_input_key(|s: &mut DesktopState, ev: &rune::KeyEvent, _tx: &mut Tx| {
                if !ev.mods.cmd
                    && !ev.mods.ctrl
                    && !ev.mods.alt
                    && matches!(ev.key, rune::Key::Escape)
                {
                    s.comments.editing = None;
                    return true;
                }
                false
            })
            .on_submit(move |s: &mut DesktopState, _tx| {
                let text = s.comments.edit.text.clone();
                if s.edit_item_comment_text(item, &save_id, &text) {
                    s.comments.editing = None;
                }
            })
            .on_focus_change(move |s: &mut DesktopState, focused: bool, _tx| {
                if !focused
                    && s.comments
                        .editing
                        .as_ref()
                        .is_some_and(|(i, c)| *i == item && *c == blur_id)
                {
                    let text = s.comments.edit.text.clone();
                    s.edit_item_comment_text(item, &blur_id, &text);
                    s.comments.editing = None;
                }
            })
    } else {
        text(comment.text.clone())
            .font(TYPE_PROP_VALUE)
            .color(theme.text_primary)
            .grow(1.0)
            .min_w(0.0)
            .wrap()
    };
    let press_id = id.clone();
    let edit_btn_id = id.clone();
    let delete_id = id.clone();
    row()
        .key(format!("inspector-comment-{id}"))
        .w_full()
        .min_h(26.0)
        .gap(6.0)
        .px(4.0)
        .py(3.0)
        .center_y()
        .radius(4.0)
        .fill(if selected {
            theme.accent.alpha(0.12)
        } else {
            rgba(0, 0, 0, 0.0)
        })
        .role("button")
        .label(format!(
            "{}: {}",
            anchor_label(&comment.anchor),
            comment.text
        ))
        .help(if selected {
            "Click again or use Edit to revise".to_string()
        } else {
            comment.text.clone()
        })
        .on_press_tx(move |s: &mut DesktopState, tx: &mut Tx| {
            let already = s
                .comments
                .selected
                .as_ref()
                .is_some_and(|(i, c)| *i == item && *c == press_id);
            if already && s.comments.editing.is_none() {
                let current = s
                    .item_comments(item)
                    .iter()
                    .find(|c| c.id == press_id)
                    .map(|c| c.text.clone())
                    .unwrap_or_default();
                s.comments.edit = TextEdit::new(&current);
                s.comments.editing = Some((item, press_id.clone()));
                tx.focus_when_shown(format!("inspector-comment-edit-{press_id}"), false);
            } else if !already {
                s.select_comment(item, &press_id);
            }
        })
        .child(chip)
        .child(body)
        .children((!editing).then(|| {
            small_button(
                format!("inspector-comment-edit-btn-{id}"),
                "Edit comment".to_string(),
                &crate::filter_ui::NOTE,
                theme,
                move |s: &mut DesktopState, tx: &mut Tx| {
                    let current = s
                        .item_comments(item)
                        .iter()
                        .find(|c| c.id == edit_btn_id)
                        .map(|c| c.text.clone())
                        .unwrap_or_default();
                    s.comments.selected = Some((item, edit_btn_id.clone()));
                    s.comments.edit = TextEdit::new(&current);
                    s.comments.editing = Some((item, edit_btn_id.clone()));
                    tx.focus_when_shown(format!("inspector-comment-edit-{edit_btn_id}"), false);
                },
            )
        }))
        .child(small_button(
            format!("inspector-comment-delete-{id}"),
            "Delete comment".to_string(),
            &assets::X_MARK,
            theme,
            move |s: &mut DesktopState, _tx| {
                s.delete_item_comment(item, &delete_id);
            },
        ))
}

/// The Info panel's COMMENTS section for `item`.
pub fn inspector_section(
    item: &phoenix_core::Item,
    state: &DesktopState,
    theme: &PhoenixTheme,
) -> El {
    let item_id = item.id;
    let comments = state.item_comments(item_id);
    let mut head = row()
        .key("comments-head")
        .w_full()
        .h(22.0)
        .gap(4.0)
        .center_y()
        .child(
            text(if comments.is_empty() {
                "COMMENTS".to_string()
            } else {
                format!("COMMENTS · {}", comments.len())
            })
            .font(TYPE_MICRO_SEMIBOLD)
            .color(theme.text_tertiary)
            .grow(1.0),
        );
    let in_viewer = state.viewer_open && state.selected_item == Some(item_id);
    if state
        .comment_region_target()
        .is_some_and(|t| t.id == item_id)
    {
        let drawing = state.comments.drawing;
        head = head.child(small_toggle_button(
            "inspector-comment-draw".to_string(),
            if drawing {
                "Cancel region drawing".to_string()
            } else {
                "Draw a region on the picture".to_string()
            },
            &assets::PIN,
            drawing,
            theme,
            |s: &mut DesktopState, _tx| s.toggle_comment_drawing(),
        ));
    }
    if in_viewer && item.kind == MediaKind::Video {
        head = head.child(small_button(
            "inspector-comment-at-time".to_string(),
            "Comment at the current time".to_string(),
            &assets::CLOCK_RECENT,
            theme,
            |s: &mut DesktopState, tx: &mut Tx| s.pin_comment_to_current_time(tx),
        ));
    }
    let pending = state
        .comments
        .pending
        .as_ref()
        .filter(|(i, _)| *i == item_id)
        .map(|(_, anchor)| *anchor);
    let mut section = col()
        .key("comments")
        .w_full()
        .gap(2.0)
        .child(head)
        .children(
            comments
                .iter()
                .map(|c| comment_row(item_id, c, state, theme)),
        );
    if let Some(anchor) = pending {
        section = section.child(
            row()
                .key("inspector-comment-pending")
                .w_full()
                .h(22.0)
                .gap(4.0)
                .center_y()
                .child(
                    text(match anchor {
                        CommentAnchor::Time { seconds } => {
                            format!("New comment at {}", format_seconds(seconds))
                        }
                        _ => "New comment on the drawn region".to_string(),
                    })
                    .font(TYPE_MICRO_CONTROL)
                    .color(theme.accent)
                    .grow(1.0),
                )
                .child(small_button(
                    "inspector-comment-pending-cancel".to_string(),
                    "Cancel".to_string(),
                    &assets::X_MARK,
                    theme,
                    |s: &mut DesktopState, _tx| {
                        s.comments.pending = None;
                    },
                )),
        );
    }
    section.child(
        text_input(&state.comments.new_edit, TYPE_CONTROL)
            .key(NEW_COMMENT_INPUT)
            .single_line()
            .max_len(phoenix_core::comment::MAX_COMMENT_CHARS)
            .h(26.0)
            .w_full()
            .min_w(0.0)
            .align_y(Align::Center)
            .fill(theme.ctl)
            .radius(4.0)
            .px(6.0)
            .focusable(true)
            .label("New comment")
            .placeholder(
                if pending.is_some() {
                    "Type the comment, then Enter…"
                } else {
                    "Add a comment…"
                },
                theme.text_tertiary,
            )
            .color(theme.text_primary)
            .caret_color(theme.accent)
            .selection_color(theme.accent.alpha(0.25))
            .on_edit(|s: &mut DesktopState| &mut s.comments.new_edit)
            .on_input_key(|s: &mut DesktopState, ev: &rune::KeyEvent, _tx: &mut Tx| {
                if !ev.mods.cmd
                    && !ev.mods.ctrl
                    && !ev.mods.alt
                    && matches!(ev.key, rune::Key::Escape)
                {
                    return s.cancel_comment_drawing();
                }
                false
            })
            .on_submit(move |s: &mut DesktopState, _tx| {
                s.submit_new_comment(item_id);
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawn_boxes_become_whole_pixel_regions_and_stray_clicks_are_dropped() {
        let region = region_from_norm((0.5, 0.75), (0.25, 0.25), 800, 600).expect("box");
        assert_eq!(
            region,
            CommentAnchor::Region {
                x: 200.0,
                y: 150.0,
                width: 200.0,
                height: 300.0,
            }
        );
        assert_eq!(region_from_norm((0.5, 0.5), (0.502, 0.9), 800, 600), None);
        assert_eq!(region_from_norm((0.1, 0.1), (0.5, 0.5), 0, 600), None);
        // Dragged past the edge: clipped to the picture.
        let clipped = region_from_norm((0.9, 0.9), (1.4, 1.2), 100, 100).expect("box");
        assert_eq!(
            clipped,
            CommentAnchor::Region {
                x: 90.0,
                y: 90.0,
                width: 10.0,
                height: 10.0,
            }
        );
        let norm = region_norm(&region, 800, 600).expect("shares");
        assert_eq!(norm, (0.25, 0.25, 0.25, 0.5));
        // A region reaching past the picture (Eagle data) is clipped, not dropped.
        let wide = CommentAnchor::Region {
            x: 50.0,
            y: 0.0,
            width: 500.0,
            height: 10.0,
        };
        assert_eq!(region_norm(&wide, 100, 100), Some((0.5, 0.0, 0.5, 0.1)));
        assert_eq!(region_norm(&CommentAnchor::Item, 100, 100), None);
    }

    #[test]
    fn presses_near_a_pin_land_exactly_on_it() {
        let pins = [10_000, 30_000];
        // 100 pt bar, 60 s clip: pins at 16.67 pt and 50 pt.
        assert_eq!(snap_to_pin(52.0, 100.0, &pins, 60_000), Some(30_000));
        assert_eq!(snap_to_pin(15.0, 100.0, &pins, 60_000), Some(10_000));
        assert_eq!(snap_to_pin(35.0, 100.0, &pins, 60_000), None);
        assert_eq!(snap_to_pin(50.0, 100.0, &pins, 0), None);
        assert_eq!(format_seconds(75.9), "1:15");
        assert_eq!(format_seconds(3_725.0), "1:02:05");
    }

    fn image(id: u32, w: u32, h: u32) -> ItemSummary {
        ItemSummary {
            id: ItemId(id),
            name: format!("photo-{id}"),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 0,
            width: w,
            height: h,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: phoenix_core::ContentRating::Unrated,
            favourite: false,
            seen: false,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        }
    }

    #[test]
    fn comments_are_saved_undone_redone_and_shown_for_the_selected_item() {
        use crate::library::tests::seeded_library;
        let (lib, dir) = seeded_library("comments-ui");
        let lib = std::sync::Arc::new(lib);
        let mut state = DesktopState {
            live_library: Some(lib.clone()),
            ..DesktopState::default()
        };
        state.set_window_items(vec![image(3, 400, 200)]);
        state.viewer_open = true;
        state.select_single(ItemId(3));
        let item = ItemId(3);
        assert!(state.item_comments(item).is_empty());

        // A note, then a drawn region.
        state.comments.new_edit = TextEdit::new("whole picture");
        assert!(state.submit_new_comment(item));
        state.comments.pending =
            region_from_norm((0.0, 0.0), (0.5, 0.5), 400, 200).map(|anchor| (item, anchor));
        state.comments.new_edit = TextEdit::new("left half");
        assert!(state.submit_new_comment(item));
        assert!(state.comments.pending.is_none(), "the region was used");
        let stored = lib.comments(item).expect("read");
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[1].text, "left half");
        assert_eq!(
            stored[1].anchor,
            CommentAnchor::Region {
                x: 0.0,
                y: 0.0,
                width: 200.0,
                height: 100.0
            }
        );
        assert_eq!(
            state.item_comments(item),
            stored.as_slice(),
            "the panel shows them"
        );

        // Edit, then undo it.
        let region_id = stored[1].id.clone();
        assert!(state.edit_item_comment_text(item, &region_id, "left side"));
        assert_eq!(lib.comments(item).unwrap()[1].text, "left side");
        assert!(state.undo_last_edit());
        assert_eq!(lib.comments(item).unwrap()[1].text, "left half");
        assert_eq!(state.item_comments(item)[1].text, "left half");

        // Delete, undo brings it back, redo deletes again.
        assert!(state.delete_item_comment(item, &region_id));
        assert_eq!(lib.comments(item).unwrap().len(), 1);
        assert_eq!(state.item_comments(item).len(), 1);
        assert!(state.undo_last_edit());
        assert_eq!(lib.comments(item).unwrap().len(), 2);
        assert!(state.redo_last_edit());
        assert_eq!(lib.comments(item).unwrap().len(), 1);

        // Empty text is refused; read-only mode writes nothing.
        assert!(!state.add_item_comment(item, CommentAnchor::Item, "  "));
        state.prefs.read_only_mode = true;
        assert!(!state.add_item_comment(item, CommentAnchor::Item, "locked"));
        assert_eq!(lib.comments(item).unwrap().len(), 1);

        // The edit is the user's: an Eagle re-import must not overwrite it.
        let mask: i64 = rusqlite::Connection::open(lib.db_path_for_test())
            .expect("open db")
            .query_row("SELECT suzaku_edited FROM items WHERE id = 3", [], |r| {
                r.get(0)
            })
            .expect("mask");
        assert_ne!(mask & phoenix_db::comments::EDIT_COMMENTS, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn regions_are_drawn_only_on_unedited_images_in_the_viewer() {
        let mut state = DesktopState::default();
        state.set_window_items(vec![image(1, 400, 200)]);
        state.select_single(ItemId(1));
        assert!(state.comment_region_target().is_none(), "viewer closed");
        state.viewer_open = true;
        assert!(state.comment_region_target().is_some());
        state.toggle_comment_drawing();
        assert!(state.comments.drawing);
        assert!(state.cancel_comment_drawing());
        assert!(!state.comments.drawing);
        state.item_edits.insert(
            ItemId(1),
            phoenix_core::ItemEdit {
                turns: 1,
                ..phoenix_core::ItemEdit::default()
            },
        );
        assert!(state.comment_region_target().is_none(), "rotated picture");
        state.toggle_comment_drawing();
        assert!(!state.comments.drawing);
    }

    #[test]
    fn switching_items_or_closing_viewer_clears_comment_drafts_edits_and_region_mode() {
        let mut state = DesktopState::default();
        state.set_window_items(vec![image(1, 400, 200), image(2, 400, 200)]);
        state.viewer_open = true;
        state.select_single(ItemId(1));
        assert_eq!(state.comments.draft_item, Some(ItemId(1)));

        state.comments.new_edit = TextEdit::new("draft for item 1");
        state.comments.selected = Some((ItemId(1), "c1".into()));
        state.comments.editing = Some((ItemId(1), "c1".into()));
        state.comments.edit = TextEdit::new("edited body");
        state.comments.drawing = true;
        state.comments.drag = Some((ItemId(1), (0.1, 0.1), (0.4, 0.4)));
        state.comments.pending = Some((
            ItemId(1),
            CommentAnchor::Region {
                x: 10.0,
                y: 10.0,
                width: 40.0,
                height: 40.0,
            },
        ));

        // Escape cancels inline editing before tearing down region state.
        assert!(state.cancel_comment_drawing());
        assert!(state.comments.editing.is_none());
        assert!(state.comments.drawing);

        // Closing the viewer clears active region drawing and pending region anchors.
        state.close_viewer();
        assert!(!state.comments.drawing);
        assert!(state.comments.drag.is_none());
        assert!(state.comments.pending.is_none());
        assert_eq!(state.comments.new_edit.text, "draft for item 1");

        // Switching to another item clears draft text and selection so nothing leaks onto item 2.
        state.select_single(ItemId(2));
        assert_eq!(state.comments.draft_item, Some(ItemId(2)));
        assert!(state.comments.new_edit.text.is_empty());
        assert!(state.comments.selected.is_none());
        assert!(state.comments.editing.is_none());
        assert!(!state.comments.drawing);
    }
}
