use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Filesystem change notification emitted by `phoenix-watch` and broadcast by `phoenixd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WatchEvent {
    Created(PathBuf),
    Modified(PathBuf),
    Removed(PathBuf),
    Renamed { from: PathBuf, to: PathBuf },
    RescanRequired { reason: String },
}
