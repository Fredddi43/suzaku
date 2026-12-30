//! In-memory columnar index + roaring bitmaps + presorted permutation engine (D3, D4).
//!
//! Planned target: fast filtering and sorting over 2M+ items (~160–240 MB RAM).

pub mod bitmaps;
pub mod columns;
pub mod index;
pub mod snapshot;
pub mod sort;

pub use bitmaps::{BitmapStore, RecursiveBitmaps, compute_recursive_bitmaps};
pub use columns::{ColumnStore, IndexedItemRef};
pub use index::{ItemMetadataPatch, LibraryIndex, LibraryIndexBuilder};
pub use snapshot::QuerySnapshot;
