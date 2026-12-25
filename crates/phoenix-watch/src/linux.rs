//! Linux `inotify` watcher backed by `notify`'s `RecommendedWatcher`.
//!
//! `notify` uses inotify here, so recursive inbox watching needs no fanotify privileges.

use std::path::PathBuf;
use std::time::Duration;

use phoenix_core::Result;

use crate::native::NativeWatcher;
use crate::{LibraryWatcher, WatchEvent};

pub struct LinuxWatcher {
    pub root: PathBuf,
    backend: NativeWatcher,
}

impl LinuxWatcher {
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

impl LibraryWatcher for LinuxWatcher {
    fn poll_events(&mut self) -> Result<Vec<WatchEvent>> {
        self.backend.poll()
    }
}
