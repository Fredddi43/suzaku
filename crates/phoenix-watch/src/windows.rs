//! Windows `ReadDirectoryChangesW` watcher backed by `notify`'s `RecommendedWatcher`.
//!
//! The USN journal is the durable reconciliation source; this watcher provides the live
//! change stream between journal checkpoints.

use std::path::PathBuf;
use std::time::Duration;

use phoenix_core::Result;

use crate::native::NativeWatcher;
use crate::{LibraryWatcher, WatchEvent};

pub struct WindowsUsnWatcher {
    pub root: PathBuf,
    backend: NativeWatcher,
}

impl WindowsUsnWatcher {
    pub fn new(root: PathBuf) -> Result<Self> {
        Ok(Self {
            root: root.clone(),
            backend: NativeWatcher::new(root)?,
        })
    }

    pub fn with_debounce(root: PathBuf, window: Duration) -> Result<Self> {
        Ok(Self {
            root: root.clone(),
            backend: NativeWatcher::with_debounce(root, window)?,
        })
    }
}

impl LibraryWatcher for WindowsUsnWatcher {
    fn poll_events(&mut self) -> Result<Vec<WatchEvent>> {
        self.backend.poll()
    }
}
