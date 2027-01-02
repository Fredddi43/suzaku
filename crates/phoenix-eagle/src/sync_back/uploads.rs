//! A new directory is published before its batch of catalog updates commits.
//! Record the run, identity and exact staged metadata immediately before the
//! rename. Only interrupted uploads pay for a full comparison of originals.

use super::*;

pub(super) struct Receipt {
    item_id: i64,
    digest: Vec<u8>,
}

fn backup_id(dir: &Path) -> Result<&str> {
    dir.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| backup_name(s))
        .ok_or_else(|| SyncError::Invalid("Invalid upload backup set.".into()))
}

pub(super) fn interrupted(
    conn: &rusqlite::Connection,
    resumed: Option<&Path>,
) -> Result<HashMap<String, Receipt>> {
    let Some(dir) = resumed else {
        return Ok(HashMap::new());
    };
    // A read-only preview can be the first run after an upgrade.
    let tracked: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='eagle_sync_publishing')",
        [], |r| r.get(0),
    )?;
    if !tracked {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare(
        "SELECT eagle_id, item_id, metadata_digest FROM eagle_sync_publishing WHERE backup=?1",
    )?;
    let rows = stmt.query_map([backup_id(dir)?], |r| {
        Ok((
            r.get(0)?,
            Receipt {
                item_id: r.get(1)?,
                digest: r.get(2)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

impl Receipt {
    pub fn matches(
        &self,
        data_dir: &Path,
        info: &Path,
        item: &DbItem,
        published_name: &str,
        digest: blake3::Hash,
    ) -> Result<bool> {
        if self.item_id != item.id || self.digest != digest.as_bytes() {
            return Ok(false);
        }
        let (source, _) = upload_files(data_dir, item)?;
        let filename = payload_name(&safe_file_stem(published_name), &item.ext.to_lowercase())?;
        let published = plain_child(info, Path::new(&filename))?;
        if !published.is_file() || source.metadata()?.len() != published.metadata()?.len() {
            return Ok(false);
        }
        let hash = |path: &Path| -> Result<blake3::Hash> {
            require_plain(path)?;
            let mut input = std::fs::File::open(path)?;
            Ok(blake3::Hasher::new().update_reader(&mut input)?.finalize())
        };
        Ok(hash(&source)? == hash(&published)?)
    }
}

#[derive(serde::Serialize, PartialEq, Eq)]
struct Asset {
    path: PathBuf,
    length: u64,
    modified_ns: i128,
}

impl Asset {
    fn inspect(path: PathBuf) -> Result<Self> {
        require_plain(&path)?;
        let metadata = path.metadata()?;
        let modified_ns = match metadata.modified()?.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        Ok(Self {
            path,
            length: metadata.len(),
            modified_ns,
        })
    }

    fn verify(&self) -> Result<()> {
        if Self::inspect(self.path.clone())? != *self {
            return Err(SyncError::Invalid(
                "An uploaded file changed during sync. Preview the sync again.".into(),
            ));
        }
        Ok(())
    }
}

#[derive(serde::Serialize)]
pub(super) struct Source {
    original: Asset,
    thumb: Option<Asset>,
    funscripts: Vec<(Asset, Option<String>)>,
}

impl Source {
    pub fn inspect(data_dir: &Path, item: &DbItem) -> Result<Self> {
        let (payload, thumb) = upload_files(data_dir, item)?;
        let funscripts = upload_funscripts(data_dir, item, &payload)?
            .into_iter()
            .map(|(path, axis)| Ok((Asset::inspect(path)?, axis)))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            original: Asset::inspect(payload)?,
            thumb: thumb.map(Asset::inspect).transpose()?,
            funscripts,
        })
    }
}

pub(super) struct Staged {
    scratch: tempfile::TempDir,
    target: PathBuf,
    digest: blake3::Hash,
}

/// Copying a movie can outlast the last process check. Do it in private
/// and let the caller recheck the writer gate before publication.
pub(super) fn stage(root: &Path, source: &Source, item: &DbItem, now: i64) -> Result<Staged> {
    let images = plain_child(root, Path::new("images"))?;
    let target = plain_child(&images, Path::new(&format!("{}.info", item.eagle_id)))?;
    let name = synced_stem(&item.name, &item.ext);
    let scratch = tempfile::Builder::new()
        .prefix(".szsync-")
        .tempdir_in(&images)?;
    let stage = scratch.path();
    let filename = payload_name(&name, &item.ext.to_lowercase())?;
    copy_asset(&source.original.path, &stage.join(filename))?;
    let thumb_ok = match source
        .thumb
        .as_ref()
        .and_then(|thumb| thumbnail_png(&thumb.path))
    {
        Some(bytes) => {
            write_atomic(&stage.join(format!("{name}_thumbnail.png")), &bytes)?;
            true
        }
        None => false,
    };
    for (asset, axis) in &source.funscripts {
        let dst_name = match axis {
            Some(axis) => format!("{name}.{axis}.funscript"),
            None => format!("{name}.funscript"),
        };
        copy_asset(&asset.path, &stage.join(dst_name))?;
    }
    let meta = new_item_metadata(item, &name, thumb_ok, now);
    let bytes = json_bytes(&Value::Object(meta))?;
    write_atomic(&stage.join("metadata.json"), &bytes)?;
    source.original.verify()?;
    if let Some(asset) = &source.thumb {
        asset.verify()?;
    }
    for (asset, _) in &source.funscripts {
        asset.verify()?;
    }
    Ok(Staged {
        scratch,
        target,
        digest: blake3::hash(&bytes),
    })
}

/// Keep the receipt until the matching index update is durably queued.
pub(super) fn publish(
    conn: &rusqlite::Connection,
    upload: Staged,
    item: &DbItem,
    backup: &BackupSet,
) -> Result<()> {
    let Staged {
        scratch,
        target,
        digest,
    } = upload;
    require_plain(&target)?;
    if target.try_exists()? {
        return Err(SyncError::Io(format!(
            "{} already exists in the library",
            target.display()
        )));
    }
    conn.execute(
        "INSERT OR REPLACE INTO eagle_sync_publishing (eagle_id, item_id, backup, metadata_digest)
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![
            item.eagle_id,
            item.id,
            backup_id(&backup.dir)?,
            digest.as_bytes()
        ],
    )?;
    if let Err(err) = crate::exporter::rename_no_replace(scratch.path(), &target) {
        conn.execute(
            "DELETE FROM eagle_sync_publishing WHERE eagle_id=?1",
            [&item.eagle_id],
        )?;
        return Err(err.into());
    }
    Ok(())
}
