//! Finding the script for a video, in order: the one the user chose, a file next to the video
//! (`<name>.funscript`, with axis siblings `<name>.<axis>.funscript`), then a funscript item in the
//! same library folder with the same name. `<name>` is the catalog name, then the original's file
//! stem when it differs. A chosen script that is missing or invalid is an error, not a reason to
//! fall back. Runs on a worker thread; everything it needs from the app comes through [`Env`] so
//! the order is testable without a library.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use phoenix_core::ItemId;
use phoenix_db::funscript::{FunscriptLink, LibraryScript, LinkTarget};
use phoenix_media::funscript::{self, Candidate, Funscript, MAX_FUNSCRIPT_BYTES, Source, parse};

/// What the matcher needs to know about the app.
pub trait Env {
    fn data_dir(&self) -> &Path;
    /// The stored choice and settings of this video.
    fn link(&self) -> Option<FunscriptLink>;
    /// The folder the video file sits in.
    fn video_dir(&self) -> Option<&Path>;
    /// All candidate sidecar directories in priority order (`uploads/<id>.info` first, then
    /// `images/<id>.info`). Defaults to `[video_dir]` for tests.
    fn sidecar_dirs(&self) -> Vec<PathBuf> {
        self.video_dir()
            .map(|d| vec![d.to_path_buf()])
            .unwrap_or_default()
    }
    /// Funscript items sharing a library folder with the video.
    fn folder_scripts(&self) -> Vec<LibraryScript>;
    /// The file of a library item.
    fn library_path(&self, id: ItemId) -> Option<PathBuf>;
}

#[derive(Debug, Clone)]
struct Location {
    path: PathBuf,
    library_item: Option<ItemId>,
}

/// A script chosen for a video, parsed.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub source: Source,
    /// File name of the main script.
    pub name: String,
    /// Where it was found, for display.
    pub origin: String,
    /// The library item the script came from (asserted by tests).
    #[cfg(test)]
    pub library_item: Option<ItemId>,
    pub main: Funscript,
    /// Other axes by name (never `main`).
    pub axes: BTreeMap<String, Funscript>,
    pub offset_ms: i32,
    pub inverted: bool,
}

/// The names to match, as the daemon does: the catalog name, then the original's file stem
/// when it differs.
pub(super) fn video_stems(catalog_name: Option<&str>, video: Option<&Path>) -> Vec<String> {
    let file_stem = video
        .and_then(Path::file_stem)
        .map(|s| s.to_string_lossy().into_owned());
    funscript::video_stems(catalog_name, file_stem.as_deref())
}

/// Whether the user has a stored choice, even one that no longer loads (a deleted library item
/// keeps its display name). The panel offers Clear whenever this is true.
pub fn has_choice(link: Option<&FunscriptLink>) -> bool {
    link.is_some_and(|l| l.target.is_some() || l.display_name.is_some())
}

/// One lookup: the result and whether a stored choice exists, from the same read of the link.
pub struct Lookup {
    pub has_choice: bool,
    pub result: Result<Option<Resolved>, String>,
}

pub fn lookup(env: &dyn Env, stems: &[String]) -> Lookup {
    let link = env.link();
    Lookup {
        has_choice: has_choice(link.as_ref()),
        result: resolve_with(env, link, stems),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || "funscript".to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Reads and parses one file (size-capped); the error names the file.
fn load_file(path: &Path) -> io::Result<Funscript> {
    let name = file_name(path);
    let unreadable =
        |e: io::Error| io::Error::new(e.kind(), format!("{name}: the file could not be read"));
    let meta = std::fs::metadata(path).map_err(unreadable)?;
    if !meta.is_file() {
        return Err(io::Error::other(format!("{name}: not a file")));
    }
    if meta.len() > MAX_FUNSCRIPT_BYTES as u64 {
        return Err(io::Error::other(format!(
            "{name}: {}",
            funscript::FunscriptError::TooLarge
        )));
    }
    let bytes = std::fs::read(path).map_err(unreadable)?;
    parse(&bytes).map_err(|e| io::Error::other(format!("{name}: {e}")))
}

/// Deleting a chosen library item clears its id but leaves the display name.
/// Explicitly clearing a choice removes both, allowing automatic matching.
fn manual_candidate(
    env: &dyn Env,
    link: Option<&FunscriptLink>,
) -> Result<Option<Candidate<Location>>, String> {
    let Some(link) = link else { return Ok(None) };
    let (path, library_item) = match &link.target {
        None if link.display_name.is_some() => return Err("The chosen funscript is missing".into()),
        None => return Ok(None),
        Some(LinkTarget::File(path)) => (PathBuf::from(path), None),
        Some(LinkTarget::Library(id)) => (
            env.library_path(*id)
                .ok_or_else(|| format!("library item {}: the file could not be read", id.0))?,
            Some(*id),
        ),
        Some(LinkTarget::Upload(name)) => (
            phoenix_db::funscript::upload_path(env.data_dir(), link.item_id, name)
                .ok_or("Invalid funscript upload")?,
            None,
        ),
        Some(LinkTarget::Pool(hash)) => (
            phoenix_db::funscript::pool_path(env.data_dir(), hash)
                .ok_or("Invalid funscript pool script")?,
            None,
        ),
    };
    let name = link
        .display_name
        .clone()
        .unwrap_or_else(|| file_name(&path));
    Ok(Some(Candidate::manual(
        name,
        Location { path, library_item },
    )))
}

#[cfg(test)]
fn resolve(env: &dyn Env, video_stem: &str) -> Result<Option<Resolved>, String> {
    resolve_with(env, env.link(), &[video_stem.to_owned()])
}

/// Chooses and loads the script for a video named `stems`. Broken optional axes are skipped,
/// but a failed main script or a permission denial is reported.
fn resolve_with(
    env: &dyn Env,
    link: Option<FunscriptLink>,
    stems: &[String],
) -> Result<Option<Resolved>, String> {
    let result = funscript::resolve(
        manual_candidate(env, link.as_ref())?,
        || {
            for dir in env.sidecar_dirs() {
                let names = funscript::sidecar_names(&dir)?;
                if names.is_empty() {
                    continue;
                }
                let found = funscript::sidecar_candidates(stems, &names, |name| Location {
                    path: dir.join(name),
                    library_item: None,
                });
                if !found.is_empty() {
                    return Ok(found);
                }
            }
            Ok(Vec::new())
        },
        || {
            let scripts = env.folder_scripts();
            let matches = funscript::library_candidates(
                stems,
                scripts.iter().map(|s| (s.name.as_str(), s.id)),
            );
            let mut candidates = Vec::new();
            for c in matches {
                let Some(path) = env.library_path(c.location) else {
                    if c.axis == funscript::MAIN_AXIS {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("library item {}: the file could not be read", c.location.0),
                        ));
                    }
                    continue;
                };
                candidates.push(Candidate {
                    axis: c.axis,
                    name: file_name(&path),
                    location: Location {
                        path,
                        library_item: Some(c.location),
                    },
                });
            }
            Ok(candidates)
        },
        |c| load_file(&c.location.path),
        |error| error.kind() == io::ErrorKind::PermissionDenied,
    )
    .map_err(|e| e.to_string())?;
    Ok(result.map(|r| {
        let Location { path, library_item } = r.candidate.location;
        let origin = match (r.source, library_item) {
            (Source::Library, Some(id)) => format!("library item {}", id.0),
            _ => path
                .parent()
                .map_or_else(String::new, |p| p.display().to_string()),
        };
        Resolved {
            source: r.source,
            name: r.candidate.name,
            origin,
            #[cfg(test)]
            library_item,
            main: r.main,
            axes: r.axes,
            offset_ms: link.as_ref().map_or(0, |l| l.offset_ms),
            inverted: link.is_some_and(|l| l.inverted),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"{"actions":[{"at":0,"pos":0},{"at":1000,"pos":100}]}"#;

    struct FakeEnv {
        dir: PathBuf,
        link: Option<FunscriptLink>,
        folder: Vec<LibraryScript>,
        library_files: Vec<(u32, PathBuf)>,
    }

    impl Env for FakeEnv {
        fn data_dir(&self) -> &Path {
            &self.dir
        }
        fn link(&self) -> Option<FunscriptLink> {
            self.link.clone()
        }
        fn video_dir(&self) -> Option<&Path> {
            Some(&self.dir)
        }
        fn folder_scripts(&self) -> Vec<LibraryScript> {
            self.folder.clone()
        }
        fn library_path(&self, id: ItemId) -> Option<PathBuf> {
            self.library_files
                .iter()
                .find(|(i, _)| *i == id.0)
                .map(|(_, p)| p.clone())
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("suzaku-match-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    fn env(dir: &Path) -> FakeEnv {
        FakeEnv {
            dir: dir.to_path_buf(),
            link: None,
            folder: Vec::new(),
            library_files: Vec::new(),
        }
    }

    fn link(
        target: Option<LinkTarget>,
        name: Option<&str>,
        offset: i32,
        inverted: bool,
    ) -> FunscriptLink {
        FunscriptLink {
            item_id: ItemId(1),
            target,
            display_name: name.map(str::to_string),
            offset_ms: offset,
            inverted,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn a_phone_upload_overrides_a_sidecar_and_preserves_its_name_and_settings() {
        let dir = tmp("phone");
        let scripts = dir.join("funscripts");
        std::fs::create_dir(&scripts).unwrap();
        write(&scripts, "1.funscript", GOOD);
        write(&dir, "clip.funscript", "invalid");
        let mut e = env(&dir);
        e.link = Some(link(
            Some(LinkTarget::Upload("1.funscript".into())),
            Some("phone.funscript"),
            55,
            true,
        ));
        let r = resolve(&e, "clip").unwrap().unwrap();
        assert_eq!(r.source, Source::Manual);
        assert_eq!(r.name, "phone.funscript");
        assert_eq!(r.offset_ms, 55);
        assert!(r.inverted);
        assert!(phoenix_db::funscript::upload_path(&dir, ItemId(1), "2.funscript").is_none());
        assert!(phoenix_db::funscript::upload_path(&dir, ItemId(1), "../1.funscript").is_none());
    }

    #[test]
    fn nothing_matching_is_none_not_an_error() {
        let dir = tmp("none");
        let e = env(&dir);
        write(&dir, "other.funscript", GOOD);
        write(&dir, "clip.srt", GOOD);
        assert!(resolve(&e, "clip").unwrap().is_none());
    }

    #[test]
    fn a_file_next_to_the_video_is_found_with_its_axes() {
        let dir = tmp("sidecar");
        write(&dir, "clip.funscript", GOOD);
        write(&dir, "clip.roll.funscript", GOOD);
        let e = env(&dir);
        let r = resolve(&e, "clip").unwrap().unwrap();
        assert_eq!(r.source, Source::Sidecar);
        assert_eq!(r.name, "clip.funscript");
        assert_eq!(r.axes.keys().collect::<Vec<_>>(), ["roll"]);
        assert_eq!(r.main.actions.len(), 2);
    }

    #[test]
    fn a_same_folder_library_item_is_the_last_resort() {
        let dir = tmp("library");
        let file = write(&dir, "stored.bin", GOOD);
        let mut e = env(&dir);
        e.folder = vec![
            LibraryScript {
                id: ItemId(7),
                name: "Clip".into(),
            },
            LibraryScript {
                id: ItemId(8),
                name: "other".into(),
            },
        ];
        e.library_files = vec![(7, file), (8, dir.join("x"))];
        let r = resolve(&e, "clip").unwrap().unwrap();
        assert_eq!(r.source, Source::Library);
        assert_eq!(r.library_item, Some(ItemId(7)));
        assert_eq!(r.name, "stored.bin");
    }

    #[test]
    fn precedence_is_manual_then_sidecar_then_library() {
        let dir = tmp("order");
        let side = write(&dir, "clip.funscript", GOOD);
        let manual = write(
            &dir,
            "elsewhere.funscript",
            r#"{"actions":[{"at":0,"pos":5}]}"#,
        );
        let lib = write(&dir, "lib.bin", GOOD);
        let mut e = env(&dir);
        e.folder = vec![LibraryScript {
            id: ItemId(7),
            name: "clip".into(),
        }];
        e.library_files = vec![(7, lib)];
        assert_eq!(
            resolve(&e, "clip").unwrap().unwrap().source,
            Source::Sidecar,
            "sidecar beats the library item"
        );
        e.link = Some(link(
            Some(LinkTarget::File(manual.display().to_string())),
            Some("mine.funscript"),
            250,
            true,
        ));
        let r = resolve(&e, "clip").unwrap().unwrap();
        assert_eq!(r.source, Source::Manual, "the user's choice beats both");
        assert_eq!(r.name, "mine.funscript");
        assert_eq!((r.offset_ms, r.inverted), (250, true));
        assert_eq!(r.main.actions.len(), 1);
        e.link = Some(link(Some(LinkTarget::Library(ItemId(7))), None, 0, false));
        let r = resolve(&e, "clip").unwrap().unwrap();
        assert_eq!(
            (r.source, r.library_item),
            (Source::Manual, Some(ItemId(7))),
            "a chosen library item is manual too"
        );
        drop(side);
    }

    #[test]
    fn settings_alone_keep_automatic_matching() {
        let dir = tmp("settings");
        write(&dir, "clip.funscript", GOOD);
        let mut e = env(&dir);
        e.link = Some(link(None, None, -80, true));
        let r = resolve(&e, "clip").unwrap().unwrap();
        assert_eq!(
            (r.source, r.offset_ms, r.inverted),
            (Source::Sidecar, -80, true)
        );
    }

    #[test]
    fn a_broken_main_script_is_an_error_naming_the_file_and_a_broken_axis_is_skipped() {
        let dir = tmp("broken");
        write(&dir, "clip.funscript", "{ nope");
        let e = env(&dir);
        let err = resolve(&e, "clip").unwrap_err();
        assert!(
            err.starts_with("clip.funscript:") && err.contains("not valid"),
            "{err}"
        );
        write(&dir, "clip.funscript", GOOD);
        write(&dir, "clip.twist.funscript", "garbage");
        let r = resolve(&e, "clip").unwrap().unwrap();
        assert!(r.axes.is_empty());
    }

    #[test]
    fn a_manual_file_that_vanished_is_reported() {
        let dir = tmp("gone");
        let mut e = env(&dir);
        e.link = Some(link(
            Some(LinkTarget::File(
                dir.join("missing.funscript").display().to_string(),
            )),
            None,
            0,
            false,
        ));
        let err = resolve(&e, "clip").unwrap_err();
        assert!(err.contains("missing.funscript"), "{err}");
    }

    #[test]
    fn invalid_manual_targets_block_a_valid_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "clip.funscript", GOOD);
        let mut e = env(dir.path());
        e.link = Some(link(Some(LinkTarget::Library(ItemId(42))), None, 0, false));
        assert!(resolve(&e, "clip").unwrap_err().contains("42"));
        e.link = Some(link(None, Some("deleted.funscript"), 0, false));
        assert!(resolve(&e, "clip").is_err());
        for name in ["2.funscript", "../1.funscript"] {
            e.link = Some(link(Some(LinkTarget::Upload(name.into())), None, 0, false));
            assert!(resolve(&e, "clip").is_err());
        }
    }

    #[test]
    fn folder_axes_keep_the_newest_main_and_never_mix_with_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = env(dir.path());
        e.folder = [(5, "Clip"), (4, "clip"), (3, "clip.R1")]
            .map(|(id, name)| LibraryScript {
                id: ItemId(id),
                name: name.into(),
            })
            .to_vec();
        e.library_files = vec![
            (5, write(dir.path(), "main.bin", GOOD)),
            (4, write(dir.path(), "old.bin", "invalid")),
            (3, write(dir.path(), "axis.bin", GOOD)),
        ];
        let r = resolve(&e, "clip").unwrap().unwrap();
        assert_eq!(r.library_item, Some(ItemId(5)));
        assert_eq!(r.origin, "library item 5");
        assert_eq!(r.axes.keys().collect::<Vec<_>>(), ["roll"]);

        write(dir.path(), "clip.R2.funscript", GOOD);
        assert!(resolve(&e, "clip").unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_local_json_pick_is_allowed_but_a_linked_upload_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let picked = write(dir.path(), "chosen.json", GOOD);
        let mut e = env(dir.path());
        e.link = Some(link(
            Some(LinkTarget::File(picked.display().to_string())),
            None,
            0,
            false,
        ));
        assert_eq!(resolve(&e, "clip").unwrap().unwrap().source, Source::Manual);

        let scripts = dir.path().join("funscripts");
        std::fs::create_dir(&scripts).unwrap();
        std::os::unix::fs::symlink(picked, scripts.join("1.funscript")).unwrap();
        e.link = Some(link(
            Some(LinkTarget::Upload("1.funscript".into())),
            None,
            0,
            false,
        ));
        assert!(resolve(&e, "clip").is_err());
    }

    #[test]
    fn catalog_name_wins_and_the_file_stem_is_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let original = write(dir.path(), "old.mp4", "");
        write(dir.path(), "old.funscript", "invalid");
        write(dir.path(), "new.funscript", GOOD);
        let stems = video_stems(Some("new"), Some(&original));
        assert_eq!(stems, ["new", "old"]);
        let e = env(dir.path());
        let r = lookup(&e, &stems).result.unwrap().unwrap();
        assert_eq!(r.name, "new.funscript");

        // Renamed in the catalog only: the script beside the original keeps the old name.
        std::fs::remove_file(dir.path().join("new.funscript")).unwrap();
        write(dir.path(), "old.funscript", GOOD);
        let r = lookup(&e, &stems).result.unwrap().unwrap();
        assert_eq!(
            (r.source, r.name.as_str()),
            (Source::Sidecar, "old.funscript")
        );
        assert_eq!(video_stems(None, Some(&original)), ["old"]);

        // A folder item named after the old file is found the same way.
        std::fs::remove_file(dir.path().join("old.funscript")).unwrap();
        let mut e = env(dir.path());
        e.folder = vec![LibraryScript {
            id: ItemId(3),
            name: "old".into(),
        }];
        e.library_files = vec![(3, write(dir.path(), "stored.bin", GOOD))];
        let r = lookup(&e, &stems).result.unwrap().unwrap();
        assert_eq!(r.library_item, Some(ItemId(3)));
    }

    #[test]
    fn a_dotted_file_stem_still_plays_under_a_shorter_catalog_name() {
        // Any short suffix counts as an axis, so `Title` alone reads `Title.v2.funscript`
        // as a `v2` sibling with no main.
        for (catalog, stem) in [("Title", "Title.v2"), ("Movie", "Movie.1080p")] {
            let dir = tempfile::tempdir().unwrap();
            let original = write(dir.path(), &format!("{stem}.mp4"), "");
            write(dir.path(), &format!("{stem}.funscript"), GOOD);
            let stems = video_stems(Some(catalog), Some(&original));
            assert_eq!(stems, [catalog, stem]);
            let r = lookup(&env(dir.path()), &stems).result.unwrap().unwrap();
            assert_eq!(
                (r.source, r.name.as_str()),
                (Source::Sidecar, format!("{stem}.funscript").as_str()),
                "{catalog}"
            );

            // The same name as a folder item.
            std::fs::remove_file(dir.path().join(format!("{stem}.funscript"))).unwrap();
            let mut e = env(dir.path());
            e.folder = vec![LibraryScript {
                id: ItemId(3),
                name: stem.into(),
            }];
            e.library_files = vec![(3, write(dir.path(), "stored.bin", GOOD))];
            let r = lookup(&e, &stems).result.unwrap().unwrap();
            assert_eq!(r.library_item, Some(ItemId(3)), "{catalog}");
        }
    }

    #[test]
    fn a_decomposed_file_name_matches_a_composed_catalog_name() {
        let dir = tempfile::tempdir().unwrap();
        let nfd = "E\u{301}te\u{301}";
        write(dir.path(), &format!("{nfd}.funscript"), GOOD);
        let stems = video_stems(Some("Été"), Some(&dir.path().join(format!("{nfd}.mp4"))));
        assert_eq!(
            stems,
            ["Été"],
            "the same name in two normal forms is tried once"
        );
        let r = lookup(&env(dir.path()), &stems).result.unwrap().unwrap();
        assert_eq!(r.name, format!("{nfd}.funscript"));
    }

    #[test]
    fn a_stored_choice_offers_clear_even_when_it_fails_to_load() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "clip.funscript", GOOD);
        let stems = ["clip".to_owned()];
        let mut e = env(dir.path());
        let cases = [
            // A deleted library item: the id is gone, the display name stays.
            (link(None, Some("deleted.funscript"), 0, false), true, false),
            (
                link(Some(LinkTarget::Library(ItemId(42))), None, 0, false),
                true,
                false,
            ),
            (
                link(
                    Some(LinkTarget::Upload("../1.funscript".into())),
                    None,
                    0,
                    false,
                ),
                true,
                false,
            ),
            // Only offset / invert: automatic matching, nothing to clear.
            (link(None, None, 40, true), false, true),
        ];
        for (stored, clear, loads) in cases {
            e.link = Some(stored);
            let found = lookup(&e, &stems);
            assert_eq!(found.has_choice, clear);
            assert_eq!(found.result.is_ok(), loads);
        }
        e.link = None;
        assert!(!lookup(&e, &stems).has_choice);
    }

    #[test]
    fn unresolved_library_main_is_an_error_but_a_missing_sibling_is_optional() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = env(dir.path());
        e.folder = [(9, "clip"), (8, "clip"), (7, "clip.roll")]
            .map(|(id, name)| LibraryScript {
                id: ItemId(id),
                name: name.into(),
            })
            .to_vec();
        let older = write(dir.path(), "older.bin", GOOD);
        e.library_files.push((8, older));
        assert!(resolve(&e, "clip").unwrap_err().contains("library item 9"));
        e.library_files
            .push((9, write(dir.path(), "newest.bin", GOOD)));
        let r = resolve(&e, "clip").unwrap().unwrap();
        assert_eq!(r.library_item, Some(ItemId(9)));
        assert!(r.axes.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn denied_sidecar_directory_blocks_library_fallback_but_not_a_manual_pick() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("video");
        std::fs::create_dir(&dir).unwrap();
        let mut e = env(&dir);
        e.folder.push(LibraryScript {
            id: ItemId(7),
            name: "clip".into(),
        });
        e.library_files
            .push((7, write(root.path(), "library.bin", GOOD)));
        let video = write(&dir, "clip.mp4", "");
        // Deny listing, then allow listing but deny looking up directory entries.
        for mode in [0o100, 0o400] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            // Privileged test runners can bypass both mode restrictions.
            if std::fs::read_dir(&dir).is_ok() && video.metadata().is_ok() {
                continue;
            }
            e.link = None;
            assert!(resolve(&e, "clip").is_err());
            e.link = Some(link(Some(LinkTarget::Library(ItemId(7))), None, 0, false));
            assert_eq!(resolve(&e, "clip").unwrap().unwrap().source, Source::Manual);
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}
