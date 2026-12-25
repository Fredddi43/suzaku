use serde::{Deserialize, Serialize};

use crate::comment::ItemComment;
use crate::model::{ContentRating, FolderId, ItemId, Provenance, TagId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChangeSetId(pub u64);

/// Autonomy setting for AI-proposed changes (D12).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutonomyMode {
    #[default]
    ProposeThenApply,
    TrustedAutoApplyNonDestructive,
    AlwaysConfirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeSetState {
    Proposed,
    Applied,
    Undone,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeOp {
    AddTag {
        item_id: ItemId,
        tag_id: TagId,
        suggested: bool,
        provenance: Provenance,
    },
    RemoveTag {
        item_id: ItemId,
        tag_id: TagId,
    },
    AcceptSuggestedTag {
        item_id: ItemId,
        tag_id: TagId,
    },
    AddToFolder {
        item_id: ItemId,
        folder_id: FolderId,
    },
    RemoveFromFolder {
        item_id: ItemId,
        folder_id: FolderId,
    },
    SetRating {
        item_id: ItemId,
        rating: u8,
    },
    SetContentRating {
        item_id: ItemId,
        rating: ContentRating,
    },
    SetFavourite {
        item_id: ItemId,
        favourite: bool,
    },
    SetSeen {
        item_id: ItemId,
        seen: bool,
    },
    SetAnnotation {
        item_id: ItemId,
        annotation: Option<String>,
    },
    RenameItem {
        item_id: ItemId,
        name: String,
    },
    MoveToTrash {
        item_id: ItemId,
    },
    RestoreFromTrash {
        item_id: ItemId,
    },
    /// Adds a comment, or replaces the item's comment with the same id.
    UpsertComment {
        comment: ItemComment,
    },
    /// Removes the item's comment with this id (a no-op when there is none).
    DeleteComment {
        item_id: ItemId,
        comment_id: String,
    },
}

impl ChangeOp {
    pub fn is_destructive(&self) -> bool {
        matches!(self, Self::MoveToTrash { .. })
    }

    pub fn item_id(&self) -> ItemId {
        match *self {
            Self::UpsertComment { ref comment } => comment.item_id,
            Self::AddTag { item_id, .. }
            | Self::RemoveTag { item_id, .. }
            | Self::AcceptSuggestedTag { item_id, .. }
            | Self::AddToFolder { item_id, .. }
            | Self::RemoveFromFolder { item_id, .. }
            | Self::SetRating { item_id, .. }
            | Self::SetContentRating { item_id, .. }
            | Self::SetFavourite { item_id, .. }
            | Self::SetSeen { item_id, .. }
            | Self::SetAnnotation { item_id, .. }
            | Self::RenameItem { item_id, .. }
            | Self::MoveToTrash { item_id }
            | Self::RestoreFromTrash { item_id }
            | Self::DeleteComment { item_id, .. } => item_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeSet {
    pub id: ChangeSetId,
    pub summary: String,
    pub actor: String,
    pub created_at_ms: i64,
    pub state: ChangeSetState,
    pub ops: Vec<ChangeOp>,
}

impl ChangeSet {
    pub fn has_destructive_ops(&self) -> bool {
        self.ops.iter().any(ChangeOp::is_destructive)
    }
}

/// Append-only operation log record for 90-day undo, sync, and audit (D3, D16, D17).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpLogEntry {
    pub seq: u64,
    pub change_set_id: ChangeSetId,
    pub timestamp_ms: i64,
    pub device_id: String,
    pub forward: ChangeOp,
    pub inverse: ChangeOp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_set_detects_destructive_ops() {
        let safe = ChangeSet {
            id: ChangeSetId(1),
            summary: "favourite".into(),
            actor: "user".into(),
            created_at_ms: 0,
            state: ChangeSetState::Proposed,
            ops: vec![ChangeOp::SetFavourite {
                item_id: ItemId(1),
                favourite: true,
            }],
        };
        assert!(!safe.has_destructive_ops());

        let destructive = ChangeSet {
            ops: vec![ChangeOp::MoveToTrash { item_id: ItemId(1) }],
            ..safe
        };
        assert!(destructive.has_destructive_ops());
    }
}
