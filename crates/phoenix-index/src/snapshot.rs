//! Immutable sorted item-id slice (`Arc<[u32]>`) + index epoch backing a live `QueryHandle`.

use std::mem::size_of;
use std::sync::Arc;

use phoenix_core::ItemId;

#[derive(Debug, Clone)]
pub struct QuerySnapshot {
    epoch: u64,
    ids: Arc<[u32]>,
}

impl Default for QuerySnapshot {
    fn default() -> Self {
        Self {
            epoch: 0,
            ids: Arc::from([]),
        }
    }
}

impl QuerySnapshot {
    pub fn from_ids(epoch: u64, ids: Vec<u32>) -> Self {
        Self {
            epoch,
            ids: Arc::from(ids),
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn total_count(&self) -> u32 {
        self.ids.len() as u32
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The full ordered id slice, without copying it out of the snapshot.
    pub fn as_ids(&self) -> &[u32] {
        &self.ids
    }

    /// Heap bytes retained by the snapshot's shared id slice.
    pub fn estimated_heap_bytes(&self) -> usize {
        self.ids.len().saturating_mul(size_of::<u32>())
    }

    pub fn window(&self, offset: u32, limit: u32) -> Vec<ItemId> {
        let start = (offset as usize).min(self.ids.len());
        let end = start.saturating_add(limit as usize).min(self.ids.len());
        self.ids[start..end].iter().copied().map(ItemId).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_clamp_to_the_id_slice() {
        let snapshot = QuerySnapshot::from_ids(4, vec![5, 1, 9]);
        assert_eq!(snapshot.epoch(), 4);
        assert_eq!(snapshot.total_count(), 3);
        assert!(!snapshot.is_empty());
        assert_eq!(snapshot.as_ids(), &[5, 1, 9]);
        assert_eq!(snapshot.window(0, 2), vec![ItemId(5), ItemId(1)]);
        assert_eq!(snapshot.window(2, 10), vec![ItemId(9)]);
        assert_eq!(snapshot.window(3, 10), Vec::<ItemId>::new());
        assert_eq!(snapshot.window(99, 10), Vec::<ItemId>::new());
        assert_eq!(snapshot.estimated_heap_bytes(), 12);
    }

    #[test]
    fn default_snapshot_is_empty_at_epoch_zero() {
        let snapshot = QuerySnapshot::default();
        assert!(snapshot.is_empty());
        assert_eq!(snapshot.total_count(), 0);
        assert_eq!(snapshot.epoch(), 0);
        assert_eq!(snapshot.estimated_heap_bytes(), 0);
    }
}
