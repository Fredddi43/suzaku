use phoenix_core::ItemId;
use serde::{Deserialize, Serialize};

/// Thumbnail storage tier per D4/D9 (`T0` inline ThumbHash, `T1` 256px pack, `T2` 1024px LRU).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThumbTier {
    T0ThumbHash,
    T1Grid,
    T2Preview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbRequest {
    pub tier: ThumbTier,
    pub item_ids: Vec<ItemId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbFrameEntry {
    pub item_id: ItemId,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbBatchFrame {
    pub tier: ThumbTier,
    pub entries: Vec<ThumbFrameEntry>,
}
