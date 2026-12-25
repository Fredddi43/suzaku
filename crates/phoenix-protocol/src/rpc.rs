use phoenix_core::{
    ChangeSet, ChangeSetId, ColorSwatch, ContentRating, Folder, FolderId, Item, ItemId, MediaKind,
    Query, Tag, TagGroup,
};
use serde::{Deserialize, Serialize};

use crate::thumb::{ThumbBatchFrame, ThumbRequest};
use crate::watch::WatchEvent;

/// Opaque server-side query handle backed by an immutable roaring-bitmap snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QueryHandle(pub u64);

/// Request/response correlation envelope for pipelined local IPC and QUIC streams.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcEnvelope<T> {
    pub request_id: u64,
    pub payload: T,
}

/// Compact item row returned for virtualized grid windows (kept small for 60–120fps scrolling).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemSummary {
    pub id: ItemId,
    pub name: String,
    pub ext: String,
    pub kind: MediaKind,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub duration_ms: Option<u64>,
    pub created_at_ms: i64,
    pub rating: u8,
    pub content_rating: ContentRating,
    pub favourite: bool,
    pub seen: bool,
    pub folders: Vec<FolderId>,
    pub thumbhash: Option<Vec<u8>>,
    pub palettes: Vec<ColorSwatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowRequest {
    pub handle: QueryHandle,
    pub offset: u32,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowResponse {
    pub handle: QueryHandle,
    pub epoch: u64,
    pub total_count: u32,
    pub offset: u32,
    pub items: Vec<ItemSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryStats {
    pub epoch: u64,
    pub total_items: u64,
    pub total_folders: u64,
    pub total_tags: u64,
    pub total_bytes: u64,
    pub pending_ai_jobs: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RpcRequest {
    Ping,
    GetStats,
    OpenQuery { query: Query },
    CloseQuery { handle: QueryHandle },
    FetchWindow(WindowRequest),
    FetchThumbs(ThumbRequest),
    GetItem { id: ItemId },
    ListFolders,
    GetFolder { id: FolderId },
    ListTags,
    ListTagGroups,
    ApplyChangeSet { change_set: ChangeSet },
    UndoChangeSet { id: ChangeSetId },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RpcResponse {
    Pong {
        daemon_version: String,
    },
    Stats(LibraryStats),
    QueryOpened {
        handle: QueryHandle,
        epoch: u64,
        total_count: u32,
    },
    QueryClosed,
    Window(WindowResponse),
    Thumbs(ThumbBatchFrame),
    Item(Item),
    Folders(Vec<Folder>),
    Folder(Folder),
    Tags(Vec<Tag>),
    TagGroups(Vec<TagGroup>),
    ChangeSetApplied {
        id: ChangeSetId,
        epoch: u64,
        applied_ops: u32,
    },
    ChangeSetUndone {
        id: ChangeSetId,
        epoch: u64,
        undone_ops: u32,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Unsolicited server -> client notifications over IPC/WebSocket/QUIC streams.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerEvent {
    IndexEpochChanged {
        epoch: u64,
    },
    FilesystemChanged(WatchEvent),
    AiProgress {
        pending_jobs: u64,
        completed_jobs: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postcard_roundtrip_window_request() {
        let env = RpcEnvelope {
            request_id: 7,
            payload: RpcRequest::FetchWindow(WindowRequest {
                handle: QueryHandle(42),
                offset: 120,
                limit: 60,
            }),
        };
        let bytes = postcard::to_allocvec(&env).expect("serialize");
        let decoded: RpcEnvelope<RpcRequest> = postcard::from_bytes(&bytes).expect("deserialize");
        assert_eq!(env, decoded);
    }
}
