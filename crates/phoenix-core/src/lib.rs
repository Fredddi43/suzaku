//! Canonical domain types, query AST, change-set / undo operations, and error types shared
//! across all Phoenix crates (`phoenixd`, `phoenix-desktop`, `phoenix-cli`, `phoenix-remote`, …).

pub mod atomic_fs;
pub mod auto_filing;
pub mod board;
pub mod bookmark;
pub mod change_set;
pub mod color;
pub mod comment;
pub mod error;
pub mod folder_lock;
pub mod i18n;
pub mod ids;
pub mod image_edit;
pub mod ingest;
pub mod model;
pub mod plugin_store;
#[cfg(feature = "plugin-store-fetch")]
pub mod plugin_store_fetch;
pub mod query;
pub mod time;

pub use auto_filing::{
    AUTO_FILING_ACTOR, AUTO_FILING_RULES_FILENAME, AutoFilingRule, AutoFilingScratch,
    CompiledRuleset, FilingPlan, InspectedFields, ItemInput, MatchMode, Orientation, RuleAction,
    RuleCondition, evaluate_rules, load_rules, save_rules, validate_rule, validate_ruleset,
};
pub use board::{BoardItem, Moodboard, MoodboardStore};
pub use change_set::{AutonomyMode, ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, OpLogEntry};
pub use color::{
    OkLab, oklab_bins_within_tolerance, oklab_distance, srgb_to_oklab, srgb_to_oklab_bin,
};
pub use comment::{CommentAnchor, ItemComment};
pub use error::{PhoenixError, Result};
pub use i18n::{Locale, resolve_locale_tag, resolve_system_locale, tr, tr_fmt};
pub use ids::eagle_style_id;
pub use image_edit::{CROP_UNIT, CropRect, ItemEdit};
pub use ingest::sanitize_filename;
pub use model::{
    ColorSwatch, ContentRating, EagleId, Folder, FolderId, Item, ItemId, MAX_RATING, MediaKind,
    Provenance, Tag, TagAssignment, TagGroup, TagGroupId, TagId, clamp_rating, normalize_ext,
};
pub use query::{
    Filter, GeoBbox, ParsedQuery, Query, SortDir, SortKey, TagPredicate, parse_query_dsl,
};
pub use time::now_ms;
