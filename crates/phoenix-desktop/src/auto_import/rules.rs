//! Rules are opt-in. A configured watch is paused outside its library.
use super::*;
use crate::library::LiveLibrary;
use crate::prefs_ext::{WatchRules, WatchTarget};
use phoenix_core::{Folder, FolderId};
use rune::TextEdit;

impl From<&Folder> for WatchTarget {
    fn from(folder: &Folder) -> Self {
        Self {
            id: folder.id.0,
            name: folder.name.clone(),
            parent: folder.parent_id.map(|id| id.0),
            eagle_id: folder.eagle_id.as_ref().map(|id| id.0.clone()),
        }
    }
}

impl WatchRules {
    pub(crate) fn belongs_to(&self, lib: &LiveLibrary) -> bool {
        self.database == lib.db_path && self.adopted == lib.library_root
    }
}

fn tags(input: &str) -> Result<Vec<String>, &'static str> {
    let mut tags = Vec::new();
    let mut seen = HashSet::new();
    for tag in input.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if tag.chars().any(char::is_control) {
            return Err("Tags cannot contain control characters.");
        }
        if seen.insert(tag.to_ascii_lowercase()) {
            tags.push(tag.to_owned());
        }
    }
    Ok(tags)
}

#[derive(Default, Clone)]
pub(crate) struct WatchEditor {
    pub path: Option<String>,
    pub search: TextEdit,
    pub page_query: String,
    pub offset: usize,
    pub target: Option<WatchTarget>,
    pub mirror: bool,
    pub tags: TextEdit,
    pub error: Option<String>,
    pub enable: bool,
    library: std::sync::Weak<LiveLibrary>,
}

impl WatchEditor {
    pub(super) fn new_watch(path: String, lib: &Arc<LiveLibrary>) -> Self {
        Self {
            path: Some(path),
            library: Arc::downgrade(lib),
            enable: true,
            ..Default::default()
        }
    }
}

impl DesktopState {
    pub(super) fn rule_problem(&self, watch: &WatchedFolder) -> Option<&'static str> {
        let rules = watch.rules.as_ref()?;
        if !rules.belongs_to(self.live_library.as_ref()?) {
            return Some("These rules belong to another library. Open it to resume this watch.");
        }
        if let Some(target) = &rules.target
            && self
                .folder(FolderId(target.id))
                .map(WatchTarget::from)
                .as_ref()
                != Some(target)
        {
            return Some("Destination missing or changed. Choose it again in Rules.");
        }
        None
    }

    pub(crate) fn edit_watch(&mut self, index: usize, enable: bool) {
        let Some(watch) = self.prefs.auto_import.folders.get(index) else {
            return;
        };
        if let Some(path) = &self.auto_import.editor.path {
            if path != &watch.path {
                self.auto_import.editor.error =
                    Some("Save or cancel these rules before editing another watch.".into());
            }
            return;
        }
        let Some(lib) = self.live_library.as_ref() else {
            self.status_toast = Some("Open a library to configure import rules.".into());
            return;
        };
        let rules = watch.rules.as_ref();
        if rules.is_some_and(|r| !r.belongs_to(lib)) {
            self.status_toast = Some("Open the original library to change these rules.".into());
            return;
        }
        self.auto_import.editor = WatchEditor {
            path: Some(watch.path.clone()),
            library: Arc::downgrade(lib),
            target: rules.and_then(|r| r.target.clone()),
            mirror: rules.is_some_and(|r| r.mirror),
            tags: TextEdit::new(rules.map_or_else(String::new, |r| r.tags.join(", "))),
            enable,
            ..Default::default()
        };
    }

    pub(crate) fn save_watch(&mut self) {
        if let Err(error) = self.try_save_watch() {
            self.auto_import.editor.error = Some(error.into());
        } else {
            self.auto_import.editor = Default::default();
        }
    }

    fn try_save_watch(&mut self) -> Result<(), &'static str> {
        let draft = &self.auto_import.editor;
        let lib = self
            .live_library
            .as_ref()
            .filter(|l| draft.library.ptr_eq(&Arc::downgrade(l)))
            .ok_or("Library changed. Reopen Rules.")?;
        let path = draft.path.as_deref().ok_or("Reopen Rules.")?;
        let folders = &self.prefs.auto_import.folders;
        let existing_index = if draft.enable {
            if let Some(reason) = self.watch_refusal(Path::new(path)) {
                return Err(reason);
            }
            None
        } else {
            Some(
                folders
                    .iter()
                    .position(|f| f.path == path)
                    .ok_or("Watch removed.")?,
            )
        };
        if let Some(target) = &draft.target
            && self
                .folder(FolderId(target.id))
                .map(WatchTarget::from)
                .as_ref()
                != Some(target)
        {
            return Err("Choose a current destination or Unsorted.");
        }
        if draft.enable {
            if folders
                .iter()
                .any(|other| paths_overlap(Path::new(&other.path), Path::new(path)))
            {
                return Err("That folder overlaps an existing watch.");
            }
        } else if folders.iter().any(|other| {
            other.path != path && paths_overlap(Path::new(&other.path), Path::new(path))
        }) {
            return Err("Remove overlapping watches before assigning rules.");
        }
        let rules = WatchRules {
            database: lib.db_path.clone(),
            adopted: lib.library_root.clone(),
            target: draft.target.clone(),
            mirror: draft.mirror,
            tags: tags(&draft.tags.text)?,
        };
        let path = path.to_owned();
        if let Some(index) = existing_index {
            let old = self.prefs.auto_import.folders[index].clone();
            let watch = &mut self.prefs.auto_import.folders[index];
            watch.rules = Some(rules);
            if !self.prefs.save() {
                self.prefs.auto_import.folders[index] = old;
                return Err("Could not save import rules. Try again.");
            }
        } else {
            self.prefs.auto_import.folders.push(WatchedFolder {
                path: path.clone(),
                enabled: true,
                rules: Some(rules),
            });
            if !self.prefs.save() {
                self.prefs.auto_import.folders.pop();
                return Err("Could not save the watched folder. Try again.");
            }
        }
        self.auto_import.cancel_watch(&path);
        Ok(())
    }
}

/// A single watch and the exact settled revisions handed to the worker.
#[derive(Clone)]
pub(crate) struct WatchBatch {
    pub source: WatchedFolder,
    pub cancelled: Arc<AtomicBool>,
    stamps: HashMap<PathBuf, (u64, u64)>,
}

impl WatchBatch {
    #[cfg(test)]
    pub(crate) fn fixture(source: WatchedFolder, files: &[PathBuf]) -> Self {
        let files: Vec<_> = files
            .iter()
            .map(|path| {
                let (size, mtime) = stat_file(path).unwrap();
                Ready {
                    path: path.clone(),
                    size,
                    mtime,
                }
            })
            .collect();
        Self::new(source, files.iter())
    }

    pub(super) fn new<'a>(source: WatchedFolder, files: impl Iterator<Item = &'a Ready>) -> Self {
        Self {
            source,
            cancelled: Arc::new(AtomicBool::new(false)),
            stamps: files.map(|r| (r.path.clone(), (r.size, r.mtime))).collect(),
        }
    }

    /// A watched file may be replaced without changing either stamp field.
    /// Check both sides of the read, even for duplicates that needed no copy.
    pub(crate) fn verify_content(
        &self,
        root: &Path,
        path: &Path,
        expected: [u8; 32],
    ) -> Result<(), String> {
        self.check(root, path)?;
        let current = phoenix_media::hash::blake3_file(path).map_err(|e| e.to_string())?;
        if current != expected {
            return Err("Watched file changed during import".into());
        }
        self.check(root, path)?;
        Ok(())
    }

    /// Never re-expand a queued path as a dropped directory. Require the same regular
    /// file under the watcher's canonical root, without links or traversal.
    pub(crate) fn check(&self, root: &Path, path: &Path) -> Result<Vec<String>, String> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("Watch paused".into());
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| "File outside watched folder")?;
        let mut current = root.to_path_buf();
        let mut names = Vec::new();
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err("Invalid watch path".into());
            };
            current.push(name);
            phoenix_db::layout::require_plain(&current).map_err(|e| e.to_string())?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if std::fs::metadata(&current)
                    .map_err(|e| e.to_string())?
                    .file_attributes()
                    & 0x2
                    != 0
                {
                    return Err("Hidden file or directory".into());
                }
            }
            if parts.peek().is_some() && self.source.rules.as_ref().is_some_and(|r| r.mirror) {
                let name = name
                    .to_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("Invalid subfolder name")?;
                names.push(name.to_owned());
            }
        }
        let stamp = stat_file(path).ok_or("Watched file unavailable")?;
        if self.stamps.get(path) != Some(&stamp) {
            return Err("Watched file changed before import".into());
        }
        Ok(names)
    }
}
