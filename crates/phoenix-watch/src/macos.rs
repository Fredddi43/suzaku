//! macOS `FSEvents` directory-level watcher backed by `notify`'s `RecommendedWatcher`.
//!
//! `notify` maps FSEvents flags onto `WatchEvent`s; the debounce queue smooths the bursts
//! FSEvents delivers for a single save.

use std::path::PathBuf;
use std::time::Duration;

use phoenix_core::Result;

use crate::native::NativeWatcher;
use crate::{LibraryWatcher, WatchEvent};

pub struct MacOsFsEventsWatcher {
    pub root: PathBuf,
    backend: NativeWatcher,
}

impl MacOsFsEventsWatcher {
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

impl LibraryWatcher for MacOsFsEventsWatcher {
    fn poll_events(&mut self) -> Result<Vec<WatchEvent>> {
        self.backend.poll()
    }
}
