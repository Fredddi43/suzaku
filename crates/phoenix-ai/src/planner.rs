//! Builds, validates, and summarizes reviewable `ChangeSet` proposals from assistant
//! and tagger recommendations (D12).

pub use phoenix_core::parse_query_dsl;
use phoenix_core::{
    AutonomyMode, ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, ContentRating, FolderId,
    ItemId, MAX_RATING, PhoenixError, Result, TagId,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyDecision {
    AutoApply,
    RequireUserApproval,
}

pub fn decide_autonomy(mode: AutonomyMode, change_set: &ChangeSet) -> ApplyDecision {
    if change_set.has_destructive_ops() {
        return ApplyDecision::RequireUserApproval;
    }
    match mode {
        AutonomyMode::TrustedAutoApplyNonDestructive => ApplyDecision::AutoApply,
        AutonomyMode::ProposeThenApply | AutonomyMode::AlwaysConfirm => {
            ApplyDecision::RequireUserApproval
        }
    }
}

pub fn build_change_set(
    id: ChangeSetId,
    summary: impl Into<String>,
    actor: impl Into<String>,
    created_at_ms: i64,
    ops: Vec<ChangeOp>,
) -> ChangeSet {
    ChangeSet {
        id,
        summary: summary.into(),
        actor: actor.into(),
        created_at_ms,
        state: ChangeSetState::Proposed,
        ops,
    }
}

/// Validates a `ChangeSet` before it is proposed or applied (D12): rejects empty sets,
/// out-of-range ratings, empty renames, and duplicate or conflicting ops on the same item.
pub fn validate_change_set(cs: &ChangeSet) -> Result<()> {
    if cs.ops.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "change set has no operations".into(),
        ));
    }
    let mut seen: HashMap<(ItemId, OpGroup), (OpEffect, usize)> = HashMap::new();
    for (idx, op) in cs.ops.iter().enumerate() {
        let (group, effect) = op_group_effect(op)?;
        let key = (op.item_id(), group);
        if let Some((prev_effect, prev_idx)) = seen.get(&key) {
            if prev_effect == &effect {
                return Err(PhoenixError::InvalidInput(format!(
                    "duplicate operation at index {idx} repeats index {prev_idx}"
                )));
            }
            return Err(PhoenixError::InvalidInput(format!(
                "conflicting operations at indices {prev_idx} and {idx} on the same item"
            )));
        }
        seen.insert(key, (effect, idx));
    }
    Ok(())
}

/// Which mutable attribute of an item an op writes to; ops sharing a group must not collide.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum OpGroup {
    Tag(TagId),
    /// One comment of the item, by comment id.
    Comment(String),
    Folder(FolderId),
    Rating,
    ContentRating,
    Favourite,
    Seen,
    Annotation,
    Rename,
    Trash,
}

/// The concrete end-state an op produces, used to tell a duplicate from a conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OpEffect {
    AddTag,
    RemoveTag,
    AcceptTag,
    AddToFolder,
    RemoveFromFolder,
    SetRating(u8),
    SetContentRating(ContentRating),
    SetFavourite(bool),
    SetSeen(bool),
    SetAnnotation(Option<String>),
    RenameItem(String),
    MoveToTrash,
    RestoreFromTrash,
    UpsertComment(phoenix_core::ItemComment),
    DeleteComment,
}

fn op_group_effect(op: &ChangeOp) -> Result<(OpGroup, OpEffect)> {
    match op {
        ChangeOp::AddTag { tag_id, .. } => Ok((OpGroup::Tag(*tag_id), OpEffect::AddTag)),
        ChangeOp::RemoveTag { tag_id, .. } => Ok((OpGroup::Tag(*tag_id), OpEffect::RemoveTag)),
        ChangeOp::AcceptSuggestedTag { tag_id, .. } => {
            Ok((OpGroup::Tag(*tag_id), OpEffect::AcceptTag))
        }
        ChangeOp::AddToFolder { folder_id, .. } => {
            Ok((OpGroup::Folder(*folder_id), OpEffect::AddToFolder))
        }
        ChangeOp::RemoveFromFolder { folder_id, .. } => {
            Ok((OpGroup::Folder(*folder_id), OpEffect::RemoveFromFolder))
        }
        ChangeOp::SetRating { rating, .. } => {
            if *rating > MAX_RATING {
                return Err(PhoenixError::InvalidInput(format!(
                    "rating {rating} out of range 0..={MAX_RATING}"
                )));
            }
            Ok((OpGroup::Rating, OpEffect::SetRating(*rating)))
        }
        ChangeOp::SetContentRating { rating, .. } => {
            Ok((OpGroup::ContentRating, OpEffect::SetContentRating(*rating)))
        }
        ChangeOp::SetFavourite { favourite, .. } => {
            Ok((OpGroup::Favourite, OpEffect::SetFavourite(*favourite)))
        }
        ChangeOp::SetSeen { seen, .. } => Ok((OpGroup::Seen, OpEffect::SetSeen(*seen))),
        ChangeOp::SetAnnotation { annotation, .. } => Ok((
            OpGroup::Annotation,
            OpEffect::SetAnnotation(annotation.clone()),
        )),
        ChangeOp::RenameItem { name, .. } => {
            if name.trim().is_empty() {
                return Err(PhoenixError::InvalidInput(
                    "rename target must not be empty".into(),
                ));
            }
            Ok((OpGroup::Rename, OpEffect::RenameItem(name.clone())))
        }
        ChangeOp::MoveToTrash { .. } => Ok((OpGroup::Trash, OpEffect::MoveToTrash)),
        ChangeOp::RestoreFromTrash { .. } => Ok((OpGroup::Trash, OpEffect::RestoreFromTrash)),
        ChangeOp::UpsertComment { comment } => {
            // The text length is checked where the previous text is known (the database).
            comment.validate_shape()?;
            Ok((
                OpGroup::Comment(comment.id.clone()),
                OpEffect::UpsertComment(comment.clone()),
            ))
        }
        ChangeOp::DeleteComment { comment_id, .. } => {
            phoenix_core::comment::validate_comment_id(comment_id)?;
            Ok((
                OpGroup::Comment(comment_id.clone()),
                OpEffect::DeleteComment,
            ))
        }
    }
}

/// Operation category used by the desktop/mobile ChangeSet preview card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChangeOpCategory {
    AddTag,
    RemoveTag,
    AcceptSuggestedTag,
    AddToFolder,
    RemoveFromFolder,
    SetRating,
    SetContentRating,
    SetFavourite,
    SetSeen,
    SetAnnotation,
    RenameItem,
    MoveToTrash,
    RestoreFromTrash,
    UpsertComment,
    DeleteComment,
}

impl ChangeOpCategory {
    pub fn of(op: &ChangeOp) -> ChangeOpCategory {
        match op {
            ChangeOp::AddTag { .. } => ChangeOpCategory::AddTag,
            ChangeOp::RemoveTag { .. } => ChangeOpCategory::RemoveTag,
            ChangeOp::AcceptSuggestedTag { .. } => ChangeOpCategory::AcceptSuggestedTag,
            ChangeOp::AddToFolder { .. } => ChangeOpCategory::AddToFolder,
            ChangeOp::RemoveFromFolder { .. } => ChangeOpCategory::RemoveFromFolder,
            ChangeOp::SetRating { .. } => ChangeOpCategory::SetRating,
            ChangeOp::SetContentRating { .. } => ChangeOpCategory::SetContentRating,
            ChangeOp::SetFavourite { .. } => ChangeOpCategory::SetFavourite,
            ChangeOp::SetSeen { .. } => ChangeOpCategory::SetSeen,
            ChangeOp::SetAnnotation { .. } => ChangeOpCategory::SetAnnotation,
            ChangeOp::RenameItem { .. } => ChangeOpCategory::RenameItem,
            ChangeOp::MoveToTrash { .. } => ChangeOpCategory::MoveToTrash,
            ChangeOp::RestoreFromTrash { .. } => ChangeOpCategory::RestoreFromTrash,
            ChangeOp::UpsertComment { .. } => ChangeOpCategory::UpsertComment,
            ChangeOp::DeleteComment { .. } => ChangeOpCategory::DeleteComment,
        }
    }
}

const ALL_CATEGORIES: [ChangeOpCategory; 15] = [
    ChangeOpCategory::AddTag,
    ChangeOpCategory::RemoveTag,
    ChangeOpCategory::AcceptSuggestedTag,
    ChangeOpCategory::AddToFolder,
    ChangeOpCategory::RemoveFromFolder,
    ChangeOpCategory::SetRating,
    ChangeOpCategory::SetContentRating,
    ChangeOpCategory::SetFavourite,
    ChangeOpCategory::SetSeen,
    ChangeOpCategory::SetAnnotation,
    ChangeOpCategory::RenameItem,
    ChangeOpCategory::MoveToTrash,
    ChangeOpCategory::RestoreFromTrash,
    ChangeOpCategory::UpsertComment,
    ChangeOpCategory::DeleteComment,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryCount {
    pub category: ChangeOpCategory,
    pub count: usize,
}

/// Aggregated view of a `ChangeSet` for the preview card: per-category op counts, the number
/// of unique affected items, and whether any destructive op is present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeSetSummary {
    pub total_ops: usize,
    pub affected_items: usize,
    pub has_destructive_ops: bool,
    pub category_counts: Vec<CategoryCount>,
}

pub fn summarize_change_set(cs: &ChangeSet) -> ChangeSetSummary {
    let mut counts: HashMap<ChangeOpCategory, usize> = HashMap::new();
    let mut affected: HashSet<ItemId> = HashSet::new();
    for op in &cs.ops {
        *counts.entry(ChangeOpCategory::of(op)).or_insert(0) += 1;
        affected.insert(op.item_id());
    }
    ChangeSetSummary {
        total_ops: cs.ops.len(),
        affected_items: affected.len(),
        has_destructive_ops: cs.has_destructive_ops(),
        category_counts: ALL_CATEGORIES
            .iter()
            .map(|&category| CategoryCount {
                category,
                count: counts.get(&category).copied().unwrap_or(0),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{MediaKind, Provenance, Query, SortDir, SortKey, TagPredicate};

    fn tag_lookup() -> HashMap<String, TagId> {
        let mut tags = HashMap::new();
        tags.insert("foo".to_string(), TagId(1));
        tags.insert("bar".to_string(), TagId(2));
        tags.insert("blue hair".to_string(), TagId(4));
        tags.insert("オリジナル".to_string(), TagId(5));
        tags
    }

    fn folder_lookup() -> HashMap<String, FolderId> {
        let mut folders = HashMap::new();
        folders.insert("Cosplay".to_string(), FolderId(10));
        folders.insert("Cos play".to_string(), FolderId(11));
        folders
    }

    fn parse(input: &str) -> Result<Query> {
        parse_query_dsl(input, &tag_lookup(), &folder_lookup())
    }

    fn count(summary: &ChangeSetSummary, category: ChangeOpCategory) -> usize {
        summary
            .category_counts
            .iter()
            .find(|c| c.category == category)
            .map(|c| c.count)
            .unwrap_or(0)
    }

    // ---- query DSL ----

    #[test]
    fn parses_shared_tag_and_flag_aliases() {
        let q = parse("#foo -#bar is:favorite is:unseen").unwrap();
        assert_eq!(
            q.filter.tags,
            vec![TagPredicate::Has(TagId(1)), TagPredicate::Not(TagId(2))]
        );
        assert!(q.filter.favourite_only);
        assert!(q.filter.unseen_only);
        assert_eq!(q.filter.text_query, None);
        assert_eq!(
            parse("is:untagged").unwrap().filter.tags,
            vec![TagPredicate::Untagged]
        );
    }

    #[test]
    fn rejects_invalid_aliases_empty_extensions_and_catalog_filters() {
        for input in [
            "#missing",
            "is:unknown",
            "ext:.",
            "rating:<=3",
            "is:unsorted",
            "shape:square",
            "last:7d",
        ] {
            assert!(
                matches!(parse(input), Err(PhoenixError::InvalidInput(_))),
                "expected InvalidInput for {input}"
            );
        }
    }

    #[test]
    fn parses_structured_tokens() {
        let q =
            parse("tag:foo -tag:bar ext:mp4 kind:video rating:>=4 fav:true unseen:true sort:name")
                .unwrap();
        assert_eq!(
            q.filter.tags,
            vec![TagPredicate::Has(TagId(1)), TagPredicate::Not(TagId(2))]
        );
        assert_eq!(q.filter.extensions, vec!["mp4"]);
        assert_eq!(q.filter.kinds, vec![MediaKind::Video]);
        assert_eq!(q.filter.min_rating, Some(4));
        assert!(q.filter.favourite_only);
        assert!(q.filter.unseen_only);
        assert_eq!(q.sort_key, SortKey::Name);
        assert_eq!(q.sort_dir, SortDir::Asc);
        assert_eq!(q.filter.text_query, None);
    }

    #[test]
    fn parses_quoted_folder_and_negated_tag() {
        let q = parse(r#"folder:"Cos play" -tag:foo"#).unwrap();
        assert_eq!(q.filter.folder_id, Some(FolderId(11)));
        assert_eq!(q.filter.tags, vec![TagPredicate::Not(TagId(1))]);
    }

    #[test]
    fn parses_quoted_tag_with_space() {
        let q = parse(r#"tag:"blue hair""#).unwrap();
        assert_eq!(q.filter.tags, vec![TagPredicate::Has(TagId(4))]);
    }

    #[test]
    fn parses_japanese_free_text_with_filters() {
        let q = parse("tag:オリジナル かわいい 女の子 sort:newest").unwrap();
        assert_eq!(q.filter.tags, vec![TagPredicate::Has(TagId(5))]);
        assert_eq!(q.filter.text_query.as_deref(), Some("かわいい 女の子"));
        assert_eq!(q.sort_key, SortKey::CreatedAt);
        assert_eq!(q.sort_dir, SortDir::Desc);
    }

    #[test]
    fn parses_bare_free_text_only() {
        let q = parse("kitten お姉さん").unwrap();
        assert_eq!(q.filter.text_query.as_deref(), Some("kitten お姉さん"));
        assert!(q.filter.tags.is_empty());
        assert_eq!(q.filter.folder_id, None);
    }

    #[test]
    fn parses_ext_case_and_leading_dot() {
        let q = parse("ext:.PNG ext:Jpg").unwrap();
        assert_eq!(q.filter.extensions, vec!["png", "jpg"]);
    }

    #[test]
    fn maps_all_kinds() {
        let image = parse("kind:image").unwrap();
        assert_eq!(image.filter.kinds, vec![MediaKind::Image]);
        let gif = parse("kind:GIF").unwrap();
        assert_eq!(gif.filter.kinds, vec![MediaKind::AnimatedImage]);
    }

    #[test]
    fn parses_rating_forms() {
        assert_eq!(parse("rating:>=4").unwrap().filter.min_rating, Some(4));
        assert_eq!(parse("rating:>3").unwrap().filter.min_rating, Some(4));
        assert_eq!(parse("rating:5").unwrap().filter.min_rating, Some(5));
        // Multiple rating tokens keep the tightest bound.
        assert_eq!(
            parse("rating:>=3 rating:>=5").unwrap().filter.min_rating,
            Some(5)
        );
    }

    #[test]
    fn parses_sort_keys() {
        let newest = parse("sort:newest").unwrap();
        assert_eq!(
            (newest.sort_key, newest.sort_dir),
            (SortKey::CreatedAt, SortDir::Desc)
        );
        let oldest = parse("sort:oldest").unwrap();
        assert_eq!(
            (oldest.sort_key, oldest.sort_dir),
            (SortKey::CreatedAt, SortDir::Asc)
        );
        let size = parse("sort:size").unwrap();
        assert_eq!(size.sort_key, SortKey::SizeBytes);
        let rating = parse("sort:rating").unwrap();
        assert_eq!(rating.sort_key, SortKey::Rating);
        let name = parse("sort:name").unwrap();
        assert_eq!(
            (name.sort_key, name.sort_dir),
            (SortKey::Name, SortDir::Asc)
        );
    }

    #[test]
    fn random_sort_is_deterministic() {
        let a = parse("cute sort:random").unwrap();
        let b = parse("cute sort:random").unwrap();
        match (a.sort_key, b.sort_key) {
            (SortKey::Random(x), SortKey::Random(y)) => assert_eq!(x, y),
            other => panic!("expected random sort keys, got {other:?}"),
        }
    }

    #[test]
    fn rejects_unknown_tag() {
        assert!(matches!(
            parse("tag:nope"),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn rejects_unknown_folder() {
        assert!(matches!(
            parse(r#"folder:"Nope""#),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn rejects_unknown_kind() {
        assert!(matches!(
            parse("kind:document"),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn rejects_bad_ratings() {
        for bad in ["rating:>=6", "rating:>5", "rating:abc", "rating:-1"] {
            assert!(
                matches!(parse(bad), Err(PhoenixError::InvalidInput(_))),
                "expected {bad} to be rejected"
            );
        }
    }

    #[test]
    fn rejects_bad_sort_key_and_duplicate_sort() {
        assert!(matches!(
            parse("sort:hot"),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            parse("sort:name sort:size"),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn rejects_bad_bool_and_unknown_key() {
        assert!(matches!(
            parse("fav:maybe"),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            parse("colour:red"),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(parse("ext:"), Err(PhoenixError::InvalidInput(_))));
    }

    #[test]
    fn rejects_conflicting_folder_constraints() {
        assert!(matches!(
            parse(r#"folder:"Cosplay" folder:"Cos play""#),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    // ---- change-set validation ----

    fn provenance() -> Provenance {
        Provenance {
            source: "ai:wd3-v1".into(),
            updated_at_ms: 1,
            confidence_bps: Some(9000),
        }
    }

    fn change_set(ops: Vec<ChangeOp>) -> ChangeSet {
        build_change_set(ChangeSetId(1), "test", "ai:assistant", 0, ops)
    }

    fn add_tag(item: ItemId, tag: TagId) -> ChangeOp {
        ChangeOp::AddTag {
            item_id: item,
            tag_id: tag,
            suggested: true,
            provenance: provenance(),
        }
    }

    #[test]
    fn validation_rejects_empty_change_set() {
        assert!(matches!(
            validate_change_set(&change_set(vec![])),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn validation_rejects_rating_above_max() {
        let cs = change_set(vec![ChangeOp::SetRating {
            item_id: ItemId(1),
            rating: 7,
        }]);
        assert!(matches!(
            validate_change_set(&cs),
            Err(PhoenixError::InvalidInput(_))
        ));
        let ok = change_set(vec![ChangeOp::SetRating {
            item_id: ItemId(1),
            rating: MAX_RATING,
        }]);
        assert!(validate_change_set(&ok).is_ok());
    }

    #[test]
    fn validation_rejects_empty_and_whitespace_rename() {
        for name in ["", "   "] {
            let cs = change_set(vec![ChangeOp::RenameItem {
                item_id: ItemId(1),
                name: name.to_string(),
            }]);
            assert!(
                matches!(validate_change_set(&cs), Err(PhoenixError::InvalidInput(_))),
                "rename {name:?} should be rejected"
            );
        }
    }

    #[test]
    fn validation_rejects_exact_duplicate_ops() {
        let cs = change_set(vec![
            add_tag(ItemId(1), TagId(1)),
            add_tag(ItemId(1), TagId(1)),
        ]);
        assert!(matches!(
            validate_change_set(&cs),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn validation_rejects_conflicting_tag_ops() {
        let cs = change_set(vec![
            add_tag(ItemId(1), TagId(1)),
            ChangeOp::RemoveTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
            },
        ]);
        assert!(matches!(
            validate_change_set(&cs),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn validation_rejects_conflicting_folder_and_favourite_ops() {
        let folder_conflict = change_set(vec![
            ChangeOp::AddToFolder {
                item_id: ItemId(1),
                folder_id: FolderId(3),
            },
            ChangeOp::RemoveFromFolder {
                item_id: ItemId(1),
                folder_id: FolderId(3),
            },
        ]);
        assert!(matches!(
            validate_change_set(&folder_conflict),
            Err(PhoenixError::InvalidInput(_))
        ));

        let fav_conflict = change_set(vec![
            ChangeOp::SetFavourite {
                item_id: ItemId(1),
                favourite: true,
            },
            ChangeOp::SetFavourite {
                item_id: ItemId(1),
                favourite: false,
            },
        ]);
        assert!(matches!(
            validate_change_set(&fav_conflict),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn validation_rejects_conflicting_ratings_renames_and_trash() {
        let ratings = change_set(vec![
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 3,
            },
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 5,
            },
        ]);
        assert!(matches!(
            validate_change_set(&ratings),
            Err(PhoenixError::InvalidInput(_))
        ));

        let renames = change_set(vec![
            ChangeOp::RenameItem {
                item_id: ItemId(1),
                name: "a".into(),
            },
            ChangeOp::RenameItem {
                item_id: ItemId(1),
                name: "b".into(),
            },
        ]);
        assert!(matches!(
            validate_change_set(&renames),
            Err(PhoenixError::InvalidInput(_))
        ));

        let trash = change_set(vec![
            ChangeOp::MoveToTrash { item_id: ItemId(1) },
            ChangeOp::RestoreFromTrash { item_id: ItemId(1) },
        ]);
        assert!(matches!(
            validate_change_set(&trash),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn validation_accepts_independent_ops() {
        let cs = change_set(vec![
            add_tag(ItemId(1), TagId(1)),
            add_tag(ItemId(1), TagId(2)),
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 5,
            },
            ChangeOp::RenameItem {
                item_id: ItemId(2),
                name: "new name".into(),
            },
        ]);
        assert!(validate_change_set(&cs).is_ok());
    }

    // ---- change-set summary ----

    #[test]
    fn summary_counts_by_category_and_affected_items() {
        let cs = change_set(vec![
            add_tag(ItemId(1), TagId(1)),
            add_tag(ItemId(1), TagId(2)),
            ChangeOp::RemoveTag {
                item_id: ItemId(2),
                tag_id: TagId(3),
            },
            ChangeOp::SetRating {
                item_id: ItemId(2),
                rating: 4,
            },
            ChangeOp::MoveToTrash { item_id: ItemId(3) },
        ]);
        let summary = summarize_change_set(&cs);
        assert_eq!(summary.total_ops, 5);
        assert_eq!(summary.affected_items, 3);
        assert!(summary.has_destructive_ops);
        assert_eq!(count(&summary, ChangeOpCategory::AddTag), 2);
        assert_eq!(count(&summary, ChangeOpCategory::RemoveTag), 1);
        assert_eq!(count(&summary, ChangeOpCategory::SetRating), 1);
        assert_eq!(count(&summary, ChangeOpCategory::MoveToTrash), 1);
        assert_eq!(count(&summary, ChangeOpCategory::RestoreFromTrash), 0);
    }

    #[test]
    fn summary_counts_unique_items_even_for_repeated_ops() {
        let cs = change_set(vec![
            ChangeOp::SetFavourite {
                item_id: ItemId(1),
                favourite: true,
            },
            ChangeOp::SetFavourite {
                item_id: ItemId(2),
                favourite: true,
            },
            ChangeOp::SetSeen {
                item_id: ItemId(1),
                seen: true,
            },
        ]);
        let summary = summarize_change_set(&cs);
        assert_eq!(summary.affected_items, 2);
        assert_eq!(summary.total_ops, 3);
        assert!(!summary.has_destructive_ops);
        assert_eq!(count(&summary, ChangeOpCategory::SetFavourite), 2);
        assert_eq!(count(&summary, ChangeOpCategory::SetSeen), 1);
    }

    #[test]
    fn summary_of_empty_change_set_is_all_zeros() {
        let summary = summarize_change_set(&change_set(vec![]));
        assert_eq!(summary.total_ops, 0);
        assert_eq!(summary.affected_items, 0);
        assert!(!summary.has_destructive_ops);
        assert!(summary.category_counts.iter().all(|c| c.count == 0));
        assert_eq!(summary.category_counts.len(), 15);
    }

    // ---- autonomy gating ----

    fn favourite_set() -> ChangeSet {
        change_set(vec![ChangeOp::SetFavourite {
            item_id: ItemId(1),
            favourite: true,
        }])
    }

    #[test]
    fn destructive_ops_always_require_approval() {
        let cs = build_change_set(
            ChangeSetId(1),
            "trash duplicates",
            "ai:assistant",
            0,
            vec![ChangeOp::MoveToTrash { item_id: ItemId(9) }],
        );
        assert_eq!(
            decide_autonomy(AutonomyMode::TrustedAutoApplyNonDestructive, &cs),
            ApplyDecision::RequireUserApproval
        );
    }

    #[test]
    fn all_autonomy_modes_gate_non_destructive_changes() {
        let cs = favourite_set();
        assert_eq!(
            decide_autonomy(AutonomyMode::TrustedAutoApplyNonDestructive, &cs),
            ApplyDecision::AutoApply
        );
        assert_eq!(
            decide_autonomy(AutonomyMode::ProposeThenApply, &cs),
            ApplyDecision::RequireUserApproval
        );
        assert_eq!(
            decide_autonomy(AutonomyMode::AlwaysConfirm, &cs),
            ApplyDecision::RequireUserApproval
        );
    }

    #[test]
    fn build_change_set_creates_proposed_set() {
        let cs = build_change_set(
            ChangeSetId(7),
            "tag cute",
            "ai:assistant",
            42,
            vec![add_tag(ItemId(1), TagId(3))],
        );
        assert_eq!(cs.id, ChangeSetId(7));
        assert_eq!(cs.summary, "tag cute");
        assert_eq!(cs.actor, "ai:assistant");
        assert_eq!(cs.created_at_ms, 42);
        assert_eq!(cs.state, ChangeSetState::Proposed);
        assert_eq!(cs.ops.len(), 1);
    }
}
