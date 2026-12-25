//! An interactive confirmation is valid only for the writes actually
//! previewed. Keep 24 bytes per proposed media write and no per-item state
//! for unchanged files. Check in catalog order without another library scan.

use super::{DbItem, Mode, Result, RootBuild, SyncError, SyncOptions, deletions, new_eagle_id};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Confirmation {
    root_time: i64,
    generated_ids: Arc<Vec<String>>,
    root_and_deletions: [u8; 32],
    writes: Arc<Vec<(i64, [u8; 16])>>,
}

impl std::fmt::Debug for Confirmation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Confirmation")
            .field("writes", &self.writes.len())
            .finish_non_exhaustive()
    }
}

pub(super) struct Check<'a> {
    recording: bool,
    expected: Option<&'a Confirmation>,
    id_index: usize,
    item_index: usize,
    pub result: Confirmation,
}

fn stale() -> SyncError {
    SyncError::Invalid("The proposed changes differ from the preview. Check the library and preview the sync again.".into())
}

fn hash(value: impl serde::Serialize) -> Result<blake3::Hasher> {
    let mut h = blake3::Hasher::new();
    serde_json::to_writer(&mut h, &value).map_err(|e| SyncError::Invalid(e.to_string()))?;
    Ok(h)
}

impl<'a> Check<'a> {
    pub fn start(mode: Mode, opts: &'a SyncOptions, now: i64) -> Self {
        let expected = opts.confirmed.as_ref().filter(|_| mode == Mode::Apply);
        let root_time = expected.map_or(now, |c| c.root_time);
        Self {
            recording: mode == Mode::DryRun,
            expected,
            id_index: 0,
            item_index: 0,
            result: Confirmation {
                root_time,
                ..Default::default()
            },
        }
    }

    pub fn root_time(&self) -> i64 {
        self.result.root_time
    }

    /// Folder and group IDs and their initial timestamps are normally
    /// generated afresh. Reuse the preview's choices on confirmation.
    pub fn allocate(&mut self, taken: &HashSet<String>) -> Result<String> {
        let id = if let Some(expected) = self.expected {
            let id = expected
                .generated_ids
                .get(self.id_index)
                .filter(|id| !taken.contains(*id))
                .ok_or_else(stale)?;
            self.id_index += 1;
            id.clone()
        } else {
            new_eagle_id(taken, self.root_time())
        };
        if self.recording {
            Arc::make_mut(&mut self.result.generated_ids).push(id.clone());
        }
        Ok(id)
    }

    pub fn root(
        &mut self,
        opts: &SyncOptions,
        source: [u8; 32],
        build: &RootBuild,
        deletions: &[deletions::Deletion],
        resume: Option<&Path>,
    ) -> Result<()> {
        if !self.recording && self.expected.is_none() {
            return Ok(());
        }
        let mut h = hash((
            source,
            opts.full,
            opts.allow_eagle_newer,
            opts.overwrite_conflicts,
            resume
                .and_then(Path::file_name)
                .and_then(|name| name.to_str()),
            &build.folders,
            &build.tags_groups,
        ))?;
        for item in deletions {
            h.update(&(item.id.len() as u64).to_le_bytes());
            h.update(item.id.as_bytes());
            h.update(item.digest.as_bytes());
            h.update(&[u8::from(item.already_deleted)]);
        }
        let digest = *h.finalize().as_bytes();
        if self.expected.is_some_and(|c| {
            c.generated_ids.len() != self.id_index || c.root_and_deletions != digest
        }) {
            return Err(stale());
        }
        self.result.root_and_deletions = digest;
        Ok(())
    }

    pub fn item(&mut self, item: &DbItem, evidence: impl serde::Serialize) -> Result<()> {
        if !self.recording && self.expected.is_none() {
            return Ok(());
        }
        let hash = hash((item, evidence))?.finalize();
        let mut digest = [0; 16];
        digest.copy_from_slice(&hash.as_bytes()[..16]);
        let write = (item.id, digest);
        if let Some(confirmed) = self.expected {
            if confirmed.writes.get(self.item_index) != Some(&write) {
                return Err(stale());
            }
            self.item_index += 1;
        } else {
            Arc::make_mut(&mut self.result.writes).push(write);
        }
        Ok(())
    }

    /// Fail before clearing dirty rows if a previewed item disappeared,
    /// became unreadable, or stopped qualifying for the original action.
    pub fn through(&self, id: i64) -> Result<()> {
        if self
            .expected
            .and_then(|c| c.writes.get(self.item_index))
            .is_some_and(|(i, _)| *i <= id)
        {
            return Err(stale());
        }
        Ok(())
    }
}
