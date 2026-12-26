//! Large, immutable job inputs stay out of the record copied for every frame.
//! The manager publishes a staged file only after it has reserved the job slot.

use super::{JobManager, JobSpec, valid_plugin_id};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct JobInput {
    variable: String,
    digest: [u8; 32],
}

fn digest(mut file: &File) -> io::Result<[u8; 32]> {
    file.rewind()?;
    let mut hash = Sha256::new();
    let mut buf = [0; 16 * 1024];
    let mut empty = true;
    loop {
        match file.read(&mut buf) {
            Ok(0) if empty => return Err(io::Error::other("the job input is empty")),
            Ok(0) => break,
            Ok(n) => {
                hash.update(&buf[..n]);
                empty = false;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(hash.finalize().into())
}

impl JobInput {
    // Never take a deletion target from the persisted command line or environment.
    fn path(&self, dir: &Path, plugin: &str) -> PathBuf {
        use std::fmt::Write;

        let mut name = String::with_capacity(plugin.len() + 1 + 64 + 6);
        name.push_str(plugin);
        name.push('-');
        for byte in self.digest {
            write!(name, "{byte:02x}").expect("writing to a String cannot fail");
        }
        name.push_str(".input");
        dir.join(name)
    }
}

impl JobSpec {
    pub(super) fn input_path(&self, dir: &Path) -> Option<PathBuf> {
        self.input
            .as_ref()
            .map(|input| input.path(dir, &self.plugin_id))
    }

    pub(super) fn remove_input(&self, dir: &Path) {
        if let Some(path) = self.input_path(dir) {
            let _ = std::fs::remove_file(path);
        }
    }

    pub(super) fn verified_input(&self, dir: &Path) -> Result<Option<PathBuf>, String> {
        let Some(input) = &self.input else {
            return Ok(None);
        };
        let path = input.path(dir, &self.plugin_id);
        let mut values = self
            .env
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(&input.variable));
        let valid = values.next().is_some_and(|(_, v)| Path::new(v) == path)
            && values.next().is_none()
            && path.symlink_metadata().is_ok_and(|m| m.is_file())
            && File::open(&path)
                .and_then(|f| digest(&f))
                .is_ok_and(|hash| hash == input.digest);
        if !valid {
            return Err("The saved selection is missing or changed. Select the files again and start a new pass.".into());
        }
        Ok(Some(path))
    }
}

impl JobManager {
    /// Prepare and hash the input on the caller's worker, outside the job lock.
    /// Neither an unsuccessful write nor a competing start can replace a live input.
    pub fn start_with_input(
        &self,
        mut spec: JobSpec,
        variable: &str,
        cancelled: &AtomicBool,
        write: impl FnOnce(&mut File) -> Result<(), String>,
    ) -> Result<(), String> {
        if !valid_plugin_id(&spec.plugin_id)
            || spec.input.is_some()
            || spec
                .env
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(variable))
        {
            return Err("Invalid job input".into());
        }
        let error = |e: io::Error| format!("Could not save the selection. {e}");
        let dir = &self.inner.dir;
        std::fs::create_dir_all(dir).map_err(error)?;
        let mut staged = tempfile::NamedTempFile::new_in(dir).map_err(error)?;
        write(staged.as_file_mut())?;
        staged.as_file().sync_all().map_err(error)?;
        let input = JobInput {
            variable: variable.into(),
            digest: digest(staged.as_file()).map_err(error)?,
        };
        let path = input.path(dir, &spec.plugin_id);
        let value = path.to_str().ok_or("The job folder needs a UTF-8 path")?;
        spec.env.push((variable.into(), value.into()));
        spec.input = Some(input);
        let args = spec.args.clone();
        self.launch(spec, args, None, Some((staged, cancelled)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_jobs::JobState;
    use std::io::Write;
    use std::time::{Duration, Instant};

    const VAR: &str = "SUZAKU_TEST_INPUT";

    #[test]
    fn staged_input_retains_its_filename_and_streams_large_selections() {
        let mut file = tempfile::tempfile().unwrap();
        assert!(digest(&file).is_err());
        file.write_all(b"abc").unwrap();
        let input = JobInput {
            variable: VAR.into(),
            digest: digest(&file).unwrap(),
        };
        assert_eq!(
            input.path(Path::new("jobs"), "example"),
            Path::new("jobs").join(
                "example-ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad.input"
            )
        );

        let data = vec![42; 64 * 1024 + 17];
        file.rewind().unwrap();
        file.write_all(&data).unwrap();
        let expected: [u8; 32] = Sha256::digest(&data).into();
        assert_eq!(digest(&file).unwrap(), expected);
    }

    #[test]
    fn input_reader() {
        let Some(file) = std::env::var_os(VAR) else {
            return;
        };
        let text = std::fs::read_to_string(file).unwrap();
        std::fs::write("read-back", text).unwrap();
        if !Path::new("finish").exists() {
            std::thread::sleep(Duration::from_secs(25));
        }
    }

    fn spec(dir: &Path) -> JobSpec {
        let args = vec![
            "--exact".into(),
            "plugin_jobs::input::tests::input_reader".into(),
        ];
        let mut job = JobSpec::new(
            "example",
            "test",
            "Read selection",
            std::env::current_exe().unwrap(),
            args,
        );
        job.cwd = dir.to_owned();
        job.resume_args = Some(job.args.clone());
        job
    }

    fn wait_until(done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(12));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn paused_job(dir: &Path) -> (JobManager, PathBuf) {
        let jobs = dir.join("jobs");
        let mgr = JobManager::new(jobs.clone());
        mgr.start_with_input(spec(dir), VAR, &AtomicBool::new(false), |f| {
            f.write_all(b"first\nsecond\n").unwrap();
            Ok(())
        })
        .unwrap();
        wait_until(|| std::fs::read(dir.join("read-back")).is_ok_and(|v| v == b"first\nsecond\n"));
        let path = mgr
            .snapshot("example")
            .unwrap()
            .record
            .spec
            .input_path(&jobs)
            .unwrap();
        // A competing start cannot mutate the active file or leak a second one.
        let result = mgr.start_with_input(spec(dir), VAR, &AtomicBool::new(false), |f| {
            f.write_all(b"other\n").unwrap();
            Ok(())
        });
        assert!(result.unwrap_err().contains("already running"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nsecond\n");
        mgr.pause("example").unwrap();
        wait_until(|| mgr.snapshot("example").unwrap().record.state == JobState::Paused);
        assert_eq!(
            std::fs::read_dir(&jobs).unwrap().count(),
            3,
            "input, record and log only"
        );
        (mgr, path)
    }

    #[test]
    fn restart_reuses_the_original_file_and_success_removes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mgr, input) = paused_job(dir);
        drop(mgr);
        std::fs::remove_file(dir.join("read-back")).unwrap();
        std::fs::write(dir.join("finish"), "").unwrap();
        let mgr = JobManager::new(dir.join("jobs"));
        let record = mgr.snapshot("example").unwrap().record;
        assert!(record.progress.message.is_empty());
        mgr.resume_checked(&record, |path| {
            assert_eq!(path, Some(input.as_path()));
            Ok(())
        })
        .unwrap();
        wait_until(|| mgr.snapshot("example").unwrap().record.state == JobState::Succeeded);
        assert_eq!(
            std::fs::read_to_string(dir.join("read-back")).unwrap(),
            "first\nsecond\n"
        );
        assert!(!input.exists());
        assert!(
            mgr.snapshot("example")
                .unwrap()
                .record
                .progress
                .message
                .is_empty()
        );
        assert_eq!(
            mgr.snapshot("example").unwrap().record.started_ms,
            record.started_ms
        );
    }

    #[test]
    fn corrupt_or_missing_input_never_restarts_a_job() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, path) = paused_job(tmp.path());
        let record = mgr.snapshot("example").unwrap().record;
        std::fs::write(&path, "first\nothers\n").unwrap();
        assert!(
            mgr.resume_checked(&record, |_| Ok(()))
                .unwrap_err()
                .contains("changed")
        );
        std::fs::remove_file(&path).unwrap();
        assert!(
            mgr.resume_checked(&record, |_| Ok(()))
                .unwrap_err()
                .contains("missing")
        );
        assert_eq!(mgr.snapshot("example").unwrap().record, record);
    }

    #[test]
    fn discard_while_checking_wins_over_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, path) = paused_job(tmp.path());
        let record = mgr.snapshot("example").unwrap().record;
        let result = mgr.resume_checked(&record, |_| mgr.cancel("example"));
        assert!(result.unwrap_err().contains("changed"));
        assert_eq!(
            mgr.snapshot("example").unwrap().record.state,
            JobState::Cancelled
        );
        assert!(!path.exists());
    }

    #[test]
    fn preparation_error_does_not_replace_a_paused_job() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, path) = paused_job(tmp.path());
        let record = mgr.snapshot("example").unwrap().record;
        assert!(
            mgr.start_with_input(spec(tmp.path()), VAR, &AtomicBool::new(false), |_| Err(
                "aborted".into()
            ))
            .is_err()
        );
        assert!(
            mgr.start_with_input(spec(tmp.path()), VAR, &AtomicBool::new(false), |_| Ok(()))
                .is_err()
        );
        assert_eq!(mgr.snapshot("example").unwrap().record, record);
        assert!(path.exists());
        mgr.dismiss("example");
        assert!(!path.exists());
    }

    #[test]
    fn a_new_job_cannot_silently_replace_an_unfinished_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, path) = paused_job(tmp.path());
        let before = mgr.snapshot("example").unwrap().record;
        let mut competing = spec(tmp.path());
        competing.program = tmp.path().join("must-not-launch");
        let err = mgr.start(competing).unwrap_err();
        assert!(err.contains("discard"), "{err}");
        assert_eq!(before, mgr.snapshot("example").unwrap().record);
        assert!(path.exists());
        mgr.cancel("example").unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn cancelled_after_the_last_row_never_publishes_or_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = JobManager::new(tmp.path().join("jobs"));
        let cancelled = AtomicBool::new(false);
        let result = mgr.start_with_input(spec(tmp.path()), VAR, &cancelled, |f| {
            f.write_all(b"first\n").unwrap();
            cancelled.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        });
        assert!(result.unwrap_err().contains("cancelled"));
        assert!(mgr.snapshot("example").is_none());
        assert_eq!(
            std::fs::read_dir(tmp.path().join("jobs")).unwrap().count(),
            0
        );
    }

    #[test]
    fn late_launch_after_shutdown_never_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = JobManager::new(tmp.path().join("jobs"));
        let result = mgr.start_with_input(spec(tmp.path()), VAR, &AtomicBool::new(false), |f| {
            mgr.shutdown();
            f.write_all(b"first\n").unwrap();
            Ok(())
        });
        assert!(result.unwrap_err().contains("closing"));
        assert!(mgr.snapshot("example").is_none());
        assert_eq!(
            std::fs::read_dir(tmp.path().join("jobs")).unwrap().count(),
            0
        );
    }
}
