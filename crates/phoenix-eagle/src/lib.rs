//! Eagle library adopt-in-place scanner, metadata parser, root `metadata.json` reader,
//! and Eagle library exporter (D1, D2, D19).

mod asset_name;
mod audit;

pub use audit::{
    MAX_IMPORT_EXT_BYTES, Problem as OriginalProblem, audit_originals, audit_originals_cancellable,
    export_payload_name, inspect_dir as inspect_original_dir,
    inspect_dir_cancellable as inspect_original_dir_cancellable, preview as is_preview_stem,
    same_extension,
};
pub mod eaglepack;
pub mod exporter;
pub mod parser;
#[forbid(unsafe_code)]
pub mod pureref;
pub mod root_meta;
pub mod scanner;
pub mod smart_folders;
pub mod sync_back;
pub mod validate;

pub use exporter::{DefaultEagleExporter, EagleExporter, ExportMode};
pub use parser::EagleItemMetadata;
pub use root_meta::EagleLibraryMetadata;
pub use scanner::{AdoptProgress, EagleScanner};
