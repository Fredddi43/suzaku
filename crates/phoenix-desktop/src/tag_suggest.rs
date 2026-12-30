//! Tag autocomplete: the one ranker behind every place a tag is typed (the toolbar search's
//! `tag:`, the Inspector's tag fields, the Add Tag and Merge Tag pickers).
//!
//! It ranks the in-memory tag catalog (never SQL, so a keystroke costs one pass over ~12k
//! folded names): exact name, then prefix, then word-start (so `bro` finds `broken: extra limb`
//! and `limb` finds it too), then substring, then every typed word somewhere in the name or its
//! group. Inside a tier the most used tag comes first, then by name. Tags with no items are in
//! the catalog like any other, so a freshly created empty tag is suggested at once.

use std::collections::HashSet;

use phoenix_core::{ItemId, TagId};
use rune::{Align, Color, El, Key, KeyEvent, Side, TextEdit, col, el, row, text};

use crate::command_palette::fold_unicode;
use crate::quick_switcher::{TagRow, tag_base_rows};
use crate::sidebar::format_count;
use crate::state::DesktopState;
use crate::theme::{
    self, PhoenixTheme, TYPE_BODY, TYPE_BODY_MEDIUM, TYPE_META_TABULAR, TYPE_MICRO,
    tag_pill_palette,
};

/// One suggested tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagSuggestion {
    pub id: TagId,
    pub name: String,
    pub group: String,
    /// Items carrying it; `None` while the counts are loading.
    pub count: Option<u32>,
    /// Byte range of the match inside `name` (empty when it cannot be placed exactly).
    pub match_start: usize,
    pub match_end: usize,
}

/// How well a tag name matches, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    Exact = 0,
    Prefix = 1,
    WordStart = 2,
    Substring = 3,
    Words = 4,
}
const TIERS: usize = 5;

fn tier_of(row: &TagRow, query: &str, terms: &[&str]) -> Option<(Tier, usize)> {
    let name = row.folded.as_str();
    if let Some(first) = name.find(query) {
        if first == 0 {
            return if name.len() == query.len() {
                Some((Tier::Exact, 0))
            } else {
                Some((Tier::Prefix, 0))
            };
        }
        // Word start: the query begins right after a separator (`broken: extra limb` ← `extra`).
        let mut pos = first;
        loop {
            if name[..pos]
                .chars()
                .next_back()
                .is_some_and(|prev| !prev.is_alphanumeric())
            {
                return Some((Tier::WordStart, pos));
            }
            let next_start = pos + name[pos..].chars().next().map_or(1, char::len_utf8);
            match name[next_start..].find(query) {
                Some(rel) => pos = next_start + rel,
                None => return Some((Tier::Substring, first)),
            }
        }
    }
    if terms.len() > 1
        && terms
            .iter()
            .all(|t| name.contains(t) || row.group_folded.contains(t))
    {
        return Some((Tier::Words, 0));
    }
    // A single word that only the group name has (`broken` → the Broken group's tags).
    if terms.len() == 1 && row.group_folded.contains(query) {
        return Some((Tier::Words, 0));
    }
    None
}

/// The best `limit` tags for `query` from `rows` (already most-used-first), skipping `exclude`.
pub fn rank_tags(
    rows: &[TagRow],
    query: &str,
    limit: usize,
    exclude: &HashSet<TagId>,
) -> Vec<TagSuggestion> {
    let folded = fold_unicode(query.trim());
    let terms: Vec<&str> = folded.split_whitespace().collect();
    let mut buckets: [Vec<(&TagRow, usize)>; TIERS] = Default::default();
    let has_exclude = !exclude.is_empty();
    for row in rows {
        if has_exclude && exclude.contains(&row.id) {
            continue;
        }
        let hit = if folded.is_empty() {
            Some((Tier::Exact, 0))
        } else {
            tier_of(row, &folded, &terms)
        };
        if let Some((tier, at)) = hit {
            let bucket = &mut buckets[tier as usize];
            // Rows arrive most used first, so each bucket's first `limit` are its best.
            if bucket.len() < limit {
                bucket.push((row, at));
            }
        }
    }
    buckets
        .into_iter()
        .flatten()
        .take(limit)
        .map(|(row, at)| {
            // Byte offsets only mean anything when folding kept the name's byte layout.
            let placed = !folded.is_empty()
                && row.folded.len() == row.name.len()
                && row.name.is_char_boundary(at)
                && row.name.is_char_boundary(at + folded.len())
                && row.folded[at..].starts_with(&folded);
            TagSuggestion {
                id: row.id,
                name: row.name.clone(),
                group: row.group.clone(),
                count: row.count,
                match_start: if placed { at } else { 0 },
                match_end: if placed { at + folded.len() } else { 0 },
            }
        })
        .collect()
}

impl DesktopState {
    /// Tag suggestions for what is typed so far (see the module doc), from the cached catalog.
    pub fn suggest_tags(&self, query: &str, limit: usize) -> Vec<TagSuggestion> {
        rank_tags(&tag_base_rows(self), query, limit, &HashSet::new())
    }

    /// Like [`Self::suggest_tags`], leaving out the `exclude`d tags.
    pub fn suggest_tags_excluding(
        &self,
        query: &str,
        limit: usize,
        exclude: &HashSet<TagId>,
    ) -> Vec<TagSuggestion> {
        rank_tags(&tag_base_rows(self), query, limit, exclude)
    }
}

// ── The suggestion popup under a tag field ───────────────────────────────────────────────

/// Which tag field the popup serves, i.e. what choosing a suggestion adds the tag to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagFieldTarget {
    /// The Inspector's single-item field.
    Item(ItemId),
    /// The Inspector's field for the whole multi-selection.
    Batch,
}

impl TagFieldTarget {
    /// The key of the field's row, which the popup hangs under.
    fn anchor(self) -> &'static str {
        match self {
            Self::Item(_) => "inspector-add-tag",
            Self::Batch => "multi-add-tag",
        }
    }
}

/// Cache invalidation key for [`TagFieldPopup::cached_rows`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct TagPopupCacheKey {
    catalog_len: usize,
    tags_rev: u64,
    stats_ptr: usize,
    target: Option<TagFieldTarget>,
    query: String,
    excluded_tags: Vec<TagId>,
}

/// The open suggestion popup of a tag field (one at a time: only one field has focus).
#[derive(Debug, Clone, Default)]
pub struct TagFieldPopup {
    pub target: Option<TagFieldTarget>,
    /// The field has focus.
    pub focused: bool,
    /// The pointer is over the popup (a click on a row blurs the field first).
    pub hovered: bool,
    /// Highlighted row; only meaningful once the user arrowed into the list.
    pub index: usize,
    pub navigated: bool,
    /// Ranked suggestions cached for the current query, target, catalog, and item tags.
    cached_rows: Vec<TagSuggestion>,
    cache_key: Option<TagPopupCacheKey>,
    #[cfg(test)]
    cache_rebuilds: usize,
}

/// Most rows the popup lists.
const POPUP_ROWS: usize = 8;

impl DesktopState {
    fn tag_popup_cache_key(&self) -> TagPopupCacheKey {
        let mut excluded_tags = Vec::new();
        if let Some(TagFieldTarget::Item(id)) = self.tag_popup.target
            && let Some(detail) = self.selected_item_detail.as_ref().filter(|d| d.id == id)
        {
            excluded_tags.extend(
                detail
                    .tags
                    .iter()
                    .filter(|t| !t.suggested)
                    .map(|t| t.tag_id),
            );
            excluded_tags.sort_unstable();
            excluded_tags.dedup();
        }
        TagPopupCacheKey {
            catalog_len: self.tag_catalog.len(),
            tags_rev: self.tags_browser_rev,
            stats_ptr: self
                .quick_switcher
                .tag_stats
                .as_ref()
                .map_or(0, |s| std::sync::Arc::as_ptr(s) as usize),
            target: self.tag_popup.target,
            query: self.inspector_tag_input.trim().to_string(),
            excluded_tags,
        }
    }

    /// Recomputes `tag_popup.cached_rows` only when the catalog, query, target, or item tags
    /// changed since the last refresh, clamping `tag_popup.index` if the row count shrank.
    pub fn refresh_tag_popup_cache(&mut self) {
        if self.tag_popup.target.is_none() || self.inspector_tag_input.trim().is_empty() {
            if !self.tag_popup.cached_rows.is_empty() || self.tag_popup.cache_key.is_some() {
                self.tag_popup.cached_rows.clear();
                self.tag_popup.cache_key = None;
                self.tag_popup.index = 0;
            }
            return;
        }
        let key = self.tag_popup_cache_key();
        if self.tag_popup.cache_key.as_ref() == Some(&key) {
            return;
        }
        let exclude: HashSet<TagId> = key.excluded_tags.iter().copied().collect();
        let rows = self.suggest_tags_excluding(&key.query, POPUP_ROWS, &exclude);
        self.tag_popup.cached_rows = rows;
        self.tag_popup.cache_key = Some(key);
        #[cfg(test)]
        {
            self.tag_popup.cache_rebuilds += 1;
        }
        if self.tag_popup.cached_rows.is_empty() {
            self.tag_popup.index = 0;
        } else {
            self.tag_popup.index = self
                .tag_popup
                .index
                .min(self.tag_popup.cached_rows.len() - 1);
        }
    }

    /// A tag field gained or lost focus.
    pub fn tag_field_focus(&mut self, target: TagFieldTarget, focused: bool) {
        if focused {
            self.tag_popup = TagFieldPopup {
                target: Some(target),
                focused: true,
                ..TagFieldPopup::default()
            };
            // Usage counts for ranking (a no-op once loaded).
            self.ensure_tag_stats();
            self.refresh_tag_popup_cache();
        } else if self.tag_popup.target == Some(target) {
            self.tag_popup.focused = false;
        }
    }

    /// The field's text changed: start again from the top of the list.
    pub fn tag_field_typed(&mut self) {
        self.tag_popup.index = 0;
        self.tag_popup.navigated = false;
        self.refresh_tag_popup_cache();
    }

    /// The popup is showing: its field has focus (or the pointer is on the list) and something
    /// is typed. Reads the cached suggestion slice in `O(1)` without scanning the catalog.
    pub fn tag_popup_visible(&self) -> bool {
        self.tag_popup.target.is_some()
            && (self.tag_popup.focused || self.tag_popup.hovered)
            && !self.inspector_tag_input.trim().is_empty()
            && !self.tag_popup.cached_rows.is_empty()
    }

    /// Zero-copy `O(1)` slice of the cached popup suggestions.
    pub fn tag_popup_cached_rows(&self) -> &[TagSuggestion] {
        &self.tag_popup.cached_rows
    }

    /// Suggestions for the typed text, leaving out the tags the item(s) already carry when
    /// that is known cheaply (the single-item field). Reuses the popup cache when warm.
    pub fn tag_popup_rows(&self) -> Vec<TagSuggestion> {
        let key = self.tag_popup_cache_key();
        if self.tag_popup.cache_key.as_ref() == Some(&key) {
            return self.tag_popup.cached_rows.clone();
        }
        let exclude: HashSet<TagId> = key.excluded_tags.iter().copied().collect();
        self.suggest_tags_excluding(&key.query, POPUP_ROWS, &exclude)
    }

    /// Adds the chosen tag to what the field serves and clears the field.
    pub fn tag_popup_pick(&mut self, tag: &TagSuggestion) {
        let Some(target) = self.tag_popup.target else {
            return;
        };
        if self.reject_if_item_edit_blocked("add tags") {
            return;
        }
        self.inspector_tag_input.clone_from(&tag.name);
        match target {
            TagFieldTarget::Item(id) => {
                self.apply_item_add_tag(id, &tag.name);
            }
            TagFieldTarget::Batch => crate::inspector::batch_add_tag(self),
        }
        self.inspector_tag_edit = TextEdit::default();
        self.inspector_tag_input.clear();
        self.tag_popup.navigated = false;
        self.tag_popup.index = 0;
        self.tag_popup.hovered = false;
        self.refresh_tag_popup_cache();
    }

    /// Keys typed in a tag field while its popup may be up: Up/Down move through the list, Tab
    /// completes the highlighted (or best) tag into the field, Enter adds the highlighted tag
    /// (only after arrowing into the list; otherwise Enter adds exactly what was typed), Esc
    /// closes the popup. Returns `true` when the key was used.
    pub fn tag_field_key(&mut self, ev: &KeyEvent) -> bool {
        if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
            return false;
        }
        self.refresh_tag_popup_cache();
        if !self.tag_popup_visible() {
            return false;
        }
        let count = self.tag_popup.cached_rows.len();
        match &ev.key {
            Key::Down => {
                if self.tag_popup.navigated {
                    self.tag_popup.index = (self.tag_popup.index + 1) % count;
                } else {
                    self.tag_popup.navigated = true;
                    self.tag_popup.index = 0;
                }
                true
            }
            Key::Up => {
                if self.tag_popup.navigated {
                    self.tag_popup.index = self.tag_popup.index.checked_sub(1).unwrap_or(count - 1);
                } else {
                    self.tag_popup.navigated = true;
                    self.tag_popup.index = count - 1;
                }
                true
            }
            Key::Tab => {
                let pick_name = self.tag_popup.cached_rows[self.tag_popup.index.min(count - 1)]
                    .name
                    .clone();
                self.inspector_tag_edit = TextEdit::new(&pick_name);
                self.inspector_tag_input = pick_name;
                self.tag_popup.navigated = false;
                self.tag_popup.index = 0;
                self.refresh_tag_popup_cache();
                true
            }
            Key::Enter if self.tag_popup.navigated => {
                let pick = self.tag_popup.cached_rows[self.tag_popup.index.min(count - 1)].clone();
                self.tag_popup_pick(&pick);
                true
            }
            Key::Escape => {
                self.tag_popup.focused = false;
                self.tag_popup.hovered = false;
                self.tag_popup.navigated = false;
                true
            }
            _ => false,
        }
    }
}

/// The popup under the focused tag field: matching tags, most used first, with their group and
/// item count (an empty tag shows no count).
pub fn tag_popup_view(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let rows = state.tag_popup_cached_rows();
    let selected = if rows.is_empty() {
        0
    } else {
        state.tag_popup.index.min(rows.len() - 1)
    };
    let anchor = state
        .tag_popup
        .target
        .map_or("inspector-add-tag", TagFieldTarget::anchor);
    let mut list = col().key("tag-popup-list").w_full().gap(2.0);
    for (idx, tag) in rows.iter().enumerate() {
        let active = state.tag_popup.navigated && idx == selected;
        let pal = tag_pill_palette(&tag.name, &tag.group, None, theme.dark);
        let picked = tag.clone();
        let mut line = row()
            .key(format!("tag-popup-row-{idx}"))
            .w_full()
            .h(30.0)
            .px(8.0)
            .gap(theme::GAP_ROW)
            .radius(7.0)
            .continuous_corners()
            .center_y()
            .role("button")
            .label(tag.name.clone())
            .focusable(true)
            .fill(if active {
                theme.selrow
            } else {
                Color::TRANSPARENT
            })
            .hover_fill(theme.hover)
            .on_press(move |s: &mut DesktopState| s.tag_popup_pick(&picked))
            .child(el().size(8.0, 8.0).radius(4.0).fill(pal.dot))
            .child(
                text(tag.name.clone())
                    .font(if active { TYPE_BODY_MEDIUM } else { TYPE_BODY })
                    .color(pal.ink)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            );
        if !tag.group.is_empty() {
            line = line.child(
                text(tag.group.clone())
                    .font(TYPE_MICRO)
                    .color(theme.text_tertiary),
            );
        }
        if let Some(count) = tag.count.filter(|c| *c > 0) {
            line = line.child(
                text(format_count(count))
                    .font(TYPE_META_TABULAR)
                    .color(theme.text_tertiary),
            );
        }
        list = list.child(line);
    }
    col()
        .key("tag-popup")
        .w(300.0)
        .padding(6.0)
        .gap(4.0)
        .radius(theme::RADIUS_PANEL)
        .continuous_corners()
        .clip_rounded(theme::RADIUS_PANEL)
        .fill(theme.glass_bg)
        .backdrop_blur(22.0)
        .border(1.0, theme.border)
        .shadow(14.0, 36.0, crate::command_palette::shadow_color(theme))
        .anchored_fit(anchor, Side::Bottom, Align::Start, 4.0)
        .raise()
        .on_hover_change(|s: &mut DesktopState, over: bool, _tx| {
            s.tag_popup.hovered = over;
        })
        .child(list)
        .child(
            row()
                .key("tag-popup-footer")
                .w_full()
                .h(22.0)
                .px(8.0)
                .center_y()
                .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
                .child(
                    text("↑↓ Select  ·  Tab Complete  ·  ⏎ Add  ·  Esc Close")
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .w_full()
                        .truncate(),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quick_switcher::TagStats;
    use crate::state::TagDisplayInfo;
    use std::sync::Arc;

    fn state_with(tags: &[(u32, &str, &str, u32)]) -> DesktopState {
        let mut s = DesktopState::default();
        let mut stats = TagStats::default();
        for (id, name, group, count) in tags {
            s.tag_catalog.insert(
                TagId(*id),
                TagDisplayInfo {
                    name: (*name).to_string(),
                    group: (*group).to_string(),
                },
            );
            stats.counts.insert(TagId(*id), *count);
        }
        s.quick_switcher.tag_stats = Some(Arc::new(stats));
        s
    }

    fn names(found: &[TagSuggestion]) -> Vec<&str> {
        found.iter().map(|t| t.name.as_str()).collect()
    }

    const BROKEN: [&str; 8] = [
        "broken: extra limb",
        "broken: missing limb",
        "broken: duplicate clothing",
        "broken: floating",
        "broken: cloning",
        "broken: flipped torso",
        "broken: morphed object",
        "broken: other",
    ];

    fn broken_state() -> DesktopState {
        let mut tags: Vec<(u32, &str, &str, u32)> = vec![
            (1, "bro", "People", 9_000),
            (2, "abroad", "Places", 50_000),
            (3, "bronze", "Material", 700),
            (4, "kyoto", "Place", 4_000),
            (5, "sibro", "People", 20),
        ];
        for (i, name) in BROKEN.iter().enumerate() {
            tags.push((100 + i as u32, name, "Broken", 0));
        }
        state_with(&tags)
    }

    #[test]
    fn typing_bro_finds_the_broken_tags_even_though_they_have_no_items() {
        let s = broken_state();
        let found = s.suggest_tags("bro", 30);
        let broken: Vec<&str> = names(&found)
            .into_iter()
            .filter(|n| n.starts_with("broken:"))
            .collect();
        assert_eq!(
            broken.len(),
            8,
            "every empty Broken tag is suggested: {found:?}"
        );
        // Prefix matches rank above the substring matches, and exact first.
        assert_eq!(found[0].name, "bro", "exact");
        let at = |name: &str| found.iter().position(|t| t.name == name).unwrap();
        assert!(at("bronze") < at("abroad") && at("broken: other") < at("abroad"));
        assert!(
            at("abroad") != at("sibro"),
            "both are substring hits, in usage order"
        );
        assert!(
            at("abroad") < at("sibro"),
            "the more used substring hit comes first"
        );
        // Prefix tier ordered by usage: bronze (700) before the unused broken tags, which keep
        // their name order among equals.
        assert!(at("bronze") < at("broken: cloning"));
        assert!(at("broken: cloning") < at("broken: duplicate clothing"));
        assert_eq!(
            (
                found[at("broken: other")].match_start,
                found[at("broken: other")].match_end
            ),
            (0, 3)
        );
    }

    #[test]
    fn a_word_in_the_middle_finds_the_tag_and_ranks_by_usage() {
        let s = state_with(&[
            (1, "broken: extra limb", "Broken", 0),
            (2, "extra", "General", 40),
            (3, "extraordinary", "General", 900),
            (4, "an extra pose", "General", 5),
            (5, "boxtra", "General", 100),
        ]);
        let found = s.suggest_tags("extra", 10);
        assert_eq!(
            names(&found),
            [
                "extra",
                // prefix tier by usage
                "extraordinary",
                // word-start tier by usage
                "an extra pose",
                "broken: extra limb",
            ],
            "{found:?}"
        );
        assert!(found.iter().all(|t| t.name != "boxtra"), "not a match");
        let word = found
            .iter()
            .find(|t| t.name == "broken: extra limb")
            .unwrap();
        assert_eq!((word.match_start, word.match_end), (8, 13));

        // A later word-start hit still beats an earlier mid-word substring in the same tag.
        let overlap = state_with(&[
            (1, "abroad", "General", 500),
            (2, "abroad bro", "General", 10),
            (3, "xaa aa", "General", 1),
            (4, "xaa", "General", 500),
        ]);
        let bro_hits = overlap.suggest_tags("bro", 10);
        assert_eq!(names(&bro_hits), ["abroad bro", "abroad"]);
        assert_eq!((bro_hits[0].match_start, bro_hits[0].match_end), (7, 10));
        let aa_hits = overlap.suggest_tags("aa", 10);
        assert_eq!(names(&aa_hits), ["xaa aa", "xaa"]);
        assert_eq!((aa_hits[0].match_start, aa_hits[0].match_end), (4, 6));
    }

    #[test]
    fn several_words_match_anywhere_and_the_group_name_counts() {
        let s = broken_state();
        let found = s.suggest_tags("limb broken", 10);
        assert_eq!(
            names(&found),
            ["broken: extra limb", "broken: missing limb"]
        );
        let by_group = s.suggest_tags("broken", 3);
        assert_eq!(by_group.len(), 3);
        assert!(by_group.iter().all(|t| t.name.contains("broken")));
        assert!(s.suggest_tags("zzzz", 5).is_empty());
    }

    #[test]
    fn an_empty_query_lists_the_most_used_tags_and_the_limit_and_exclusions_hold() {
        let s = broken_state();
        let top = s.suggest_tags("", 3);
        assert_eq!(names(&top), ["abroad", "bro", "kyoto"]);
        let limited = s.suggest_tags("bro", 2);
        assert_eq!(limited.len(), 2);
        let mut exclude = HashSet::new();
        exclude.insert(TagId(1));
        let rest = s.suggest_tags_excluding("bro", 3, &exclude);
        assert!(rest.iter().all(|t| t.id != TagId(1)));
    }

    fn key(k: Key) -> KeyEvent {
        KeyEvent {
            key: k,
            mods: rune::Mods::default(),
        }
    }

    #[test]
    fn the_popup_is_keyboard_navigable_and_adds_the_chosen_tag_to_the_whole_selection() {
        let mut s = broken_state();
        s.multi_selection.extend([ItemId(1), ItemId(2), ItemId(3)]);
        s.selected_item = Some(ItemId(1));
        s.tag_field_focus(TagFieldTarget::Batch, true);
        assert!(!s.tag_popup_visible(), "nothing typed yet");
        s.inspector_tag_input = "bro".to_string();
        s.tag_field_typed();
        assert!(s.tag_popup_visible());
        let rows = s.tag_popup_rows();
        assert!(rows.iter().any(|t| t.name == "broken: floating"));

        // Enter without arrowing into the list is left to the field (adds what was typed).
        assert!(!s.tag_field_key(&key(Key::Enter)));
        assert!(s.tag_field_key(&key(Key::Down)));
        assert!(s.tag_popup.navigated && s.tag_popup.index == 0);
        assert!(s.tag_field_key(&key(Key::Down)));
        assert_eq!(s.tag_popup.index, 1);
        assert!(s.tag_field_key(&key(Key::Up)));
        assert_eq!(s.tag_popup.index, 0);
        // Tab completes the highlighted tag into the field without adding it.
        let first = rows[0].name.clone();
        assert!(s.tag_field_key(&key(Key::Tab)));
        assert_eq!(s.inspector_tag_input, first);
        // Back to a partial word, arrow to "broken: floating" and add it with Enter.
        s.inspector_tag_input = "floating".to_string();
        s.tag_field_typed();
        assert!(s.tag_field_key(&key(Key::Down)));
        assert!(s.tag_field_key(&key(Key::Enter)));
        assert!(s.inspector_tag_input.is_empty(), "the field clears");
        let id = s
            .tag_id_by_name("broken: floating")
            .expect("the tag exists");
        assert_eq!(id, TagId(103));
        assert!(
            s.status_toast
                .as_deref()
                .unwrap_or("")
                .contains("broken: floating"),
            "{:?}",
            s.status_toast
        );
        // Esc closes the popup; typing again re-opens only with focus.
        s.inspector_tag_input = "bro".to_string();
        assert!(s.tag_field_key(&key(Key::Escape)));
        assert!(!s.tag_popup_visible());
    }

    #[test]
    fn it_stays_instant_at_twelve_thousand_tags() {
        let mut tags: Vec<(u32, String, &str, u32)> = Vec::new();
        for i in 0..12_000u32 {
            tags.push((
                i + 1,
                format!(
                    "tag {i} {}",
                    if i % 97 == 0 { "broken thing" } else { "plain" }
                ),
                "General",
                i % 500,
            ));
        }
        let refs: Vec<(u32, &str, &str, u32)> = tags
            .iter()
            .map(|(i, n, g, c)| (*i, n.as_str(), *g, *c))
            .collect();
        let s = state_with(&refs);
        let _ = s.suggest_tags("bro", 8); // builds the cached rows once
        // The fastest run is the cost of the work; the others also count whatever else the
        // machine was doing.
        let per_key = (0..20)
            .map(|_| {
                let started = std::time::Instant::now();
                assert_eq!(s.suggest_tags("bro", 8).len(), 8);
                started.elapsed()
            })
            .min()
            .unwrap();
        assert!(
            per_key < std::time::Duration::from_millis(25),
            "{per_key:?} a keystroke"
        );
    }

    #[test]
    fn tag_popup_cache_reuses_rows_across_renders_and_keys_and_invalidates_on_mutations() {
        use phoenix_core::{ContentRating, EagleId, Item, MediaKind, Provenance, TagAssignment};

        let mut s = broken_state();
        let theme = crate::theme::PhoenixTheme::studio(true);
        s.selected_item = Some(ItemId(1));
        s.selected_item_detail = Some(Item {
            id: ItemId(1),
            eagle_id: EagleId("ITEM00001".into()),
            name: "sample".into(),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 100,
            width: 100,
            height: 100,
            duration_ms: None,
            created_at_ms: 0,
            modified_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Unrated,
            favourite: false,
            seen: true,
            trashed_at_ms: None,
            url: None,
            annotation: None,
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders: vec![],
            tags: vec![],
            palettes: vec![],
            eagle_extra_json: None,
        });

        s.tag_field_focus(TagFieldTarget::Item(ItemId(1)), true);
        s.inspector_tag_input = "bro".to_string();
        s.tag_field_typed();
        assert_eq!(s.tag_popup.cache_rebuilds, 1);
        let initial_len = s.tag_popup_cached_rows().len();
        assert_eq!(initial_len, 8);

        // Repeated visibility checks, view renders, and arrow navigation incur zero rebuilds.
        for _ in 0..20 {
            assert!(s.tag_popup_visible());
            let _ = tag_popup_view(&s, &theme);
        }
        assert!(s.tag_field_key(&key(Key::Down)));
        assert!(s.tag_field_key(&key(Key::Down)));
        assert!(s.tag_field_key(&key(Key::Up)));
        assert_eq!(
            s.tag_popup.cache_rebuilds, 1,
            "idle redraws and arrow navigation must not rescan the catalog"
        );

        // Adding a confirmed tag to the selected item invalidates on refresh and excludes it.
        let excluded_id = s.tag_popup_cached_rows()[0].id;
        s.selected_item_detail
            .as_mut()
            .unwrap()
            .tags
            .push(TagAssignment {
                tag_id: excluded_id,
                suggested: false,
                provenance: Provenance {
                    source: "test".into(),
                    updated_at_ms: 0,
                    confidence_bps: None,
                },
            });
        s.refresh_tag_popup_cache();
        assert_eq!(s.tag_popup.cache_rebuilds, 2);
        assert!(
            s.tag_popup_cached_rows()
                .iter()
                .all(|t| t.id != excluded_id),
            "newly assigned confirmed tag must be excluded after refresh"
        );

        // Changing query invalidates and clamps `tag_popup.index`.
        s.tag_popup.index = 5;
        s.inspector_tag_input = "floating".to_string();
        s.tag_field_typed();
        assert_eq!(s.tag_popup.cache_rebuilds, 3);
        assert_eq!(s.tag_popup_cached_rows().len(), 1);
        assert_eq!(s.tag_popup.index, 0);

        // Updating tag stats or catalog rev invalidates the cache.
        let mut new_stats = TagStats::default();
        new_stats.counts.insert(TagId(103), 999);
        s.apply_tag_stats(Arc::new(new_stats));
        assert_eq!(s.tag_popup.cache_rebuilds, 4);
        assert_eq!(s.tag_popup_cached_rows()[0].count, Some(999));

        s.invalidate_tags_browser();
        assert_eq!(s.tag_popup.cache_rebuilds, 5);
    }

    #[test]
    fn tag_popup_cache_tracks_in_place_tag_adds_selection_clear_and_read_only_pick() {
        use phoenix_core::{ContentRating, EagleId, Item, MediaKind, Provenance, TagAssignment};

        let mut s = broken_state();
        s.selected_item = Some(ItemId(1));
        s.selected_item_detail = Some(Item {
            id: ItemId(1),
            eagle_id: EagleId("ITEM00001".into()),
            name: "sample".into(),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 100,
            width: 100,
            height: 100,
            duration_ms: None,
            created_at_ms: 0,
            modified_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Unrated,
            favourite: false,
            seen: true,
            trashed_at_ms: None,
            url: None,
            annotation: None,
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders: vec![],
            tags: vec![TagAssignment {
                tag_id: TagId(103),
                suggested: true,
                provenance: Provenance {
                    source: "ai".into(),
                    updated_at_ms: 0,
                    confidence_bps: Some(9000),
                },
            }],
            palettes: vec![],
            eagle_extra_json: None,
        });

        s.tag_field_focus(TagFieldTarget::Item(ItemId(1)), true);
        s.inspector_tag_input = "bro".to_string();
        s.tag_field_typed();
        assert!(
            s.tag_popup_cached_rows().iter().any(|t| t.id == TagId(103)),
            "suggested tag stays suggestible until confirmed"
        );

        // 1. Read-Only blocked pick must NOT mutate `inspector_tag_input` or desync cached rows.
        let pick = s.tag_popup_cached_rows()[0].clone();
        s.prefs.read_only_mode = true;
        s.tag_popup_pick(&pick);
        assert_eq!(s.inspector_tag_input, "bro");
        assert!(s.tag_popup_visible());
        assert_eq!(s.tag_popup_cached_rows()[0].id, pick.id);
        s.prefs.read_only_mode = false;

        // 2. Adding a tag in place via `apply_item_add_tag` (calls `sync_selected_detail_tags`)
        //    refreshes the cache automatically so the newly confirmed tag is excluded.
        s.apply_item_add_tag(ItemId(1), "broken: floating");
        assert!(
            s.tag_popup_cached_rows().iter().all(|t| t.id != TagId(103)),
            "confirmed tag must be excluded immediately after sync_selected_detail_tags"
        );

        // 3. Clearing selection clears `tag_popup` target and cached rows.
        s.clear_selection();
        assert_eq!(s.tag_popup.target, None);
        assert!(!s.tag_popup_visible());
        assert!(s.tag_popup_cached_rows().is_empty());
    }
}
