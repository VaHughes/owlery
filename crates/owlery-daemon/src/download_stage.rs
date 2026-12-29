// SPDX-License-Identifier: GPL-3.0-or-later
//! A reviewed download stays on the destination filesystem until the final
//! guarded commit. Keep the directory identity across worker and daemon exits.

use crate::transfer_check::LocalVersion;
use rustix::fs::{openat, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const PREFIX: &str = ".owlery-download-";
pub(crate) const RANDOM_BYTES: usize = 6;
const FILES: [&str; 3] = ["file", "file.filepart", "file.filepart.http-etag"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DownloadStage {
    name: String,
    device: u64,
    inode: u64,
    /// Only the immediate network retry of a new copy can rely on the
    /// transport's resume ledger alone. Neither a restart nor a user
    /// pause preserves this proof of which partial the worker just left.
    #[serde(skip)]
    reconnect: Option<(LocalVersion, Instant)>,
}

fn parent(destination: &Path) -> &Path {
    destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn invalid() -> io::Error {
    io::Error::other("the private download staging folder changed")
}

fn open_dir_at(parent: impl std::os::fd::AsFd, path: &Path) -> io::Result<File> {
    Ok(openat(
        parent,
        path,
        OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY,
        Mode::empty(),
    )?
    .into())
}

// A reviewed destination may have changed while the daemon was stopped.
// Pin each ancestor before walking to the next; a symlink at any depth refuses.
pub(crate) fn open_parent(destination: &Path) -> io::Result<File> {
    let mut dir = open_dir_at(rustix::fs::CWD, Path::new("."))?;
    for component in parent(destination).components() {
        dir = open_dir_at(&dir, Path::new(component.as_os_str()))?;
    }
    Ok(dir)
}

pub(crate) fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(crate) struct OpenStage(File);

impl OpenStage {
    fn path(&self) -> PathBuf {
        fd_path(&self.0)
    }

    pub(crate) fn file(&self) -> PathBuf {
        self.path().join("file")
    }

    fn partial(&self) -> Option<LocalVersion> {
        LocalVersion::read(&self.path().join("file.filepart"))
            .ok()
            .flatten()
    }

    pub(crate) fn completed(&self) -> io::Result<(File, LocalVersion)> {
        let file = File::from(openat(
            &self.0,
            "file",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )?);
        let m = file.metadata()?;
        if m.is_file() && m.nlink() == 1 {
            Ok((file, LocalVersion::from_metadata(&m)))
        } else {
            Err(invalid())
        }
    }

    /// Only the transport's regular, private scratch files may be reopened.
    pub(crate) fn check_files(&self) -> io::Result<()> {
        for name in FILES {
            match fs::symlink_metadata(self.path().join(name)) {
                Ok(m) if m.is_file() && m.nlink() == 1 => {}
                Ok(_) => return Err(invalid()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl DownloadStage {
    pub(crate) fn remember_cut(&mut self, dir: &OpenStage) {
        self.reconnect = dir.partial().map(|v| (v, Instant::now()));
    }

    pub(crate) fn require_comparison(&mut self) {
        self.reconnect = None;
    }

    pub(crate) fn reconnecting(&self, dir: &OpenStage) -> bool {
        self.reconnect.is_some_and(|(version, at)| {
            at.elapsed() < Duration::from_secs(30) && dir.partial() == Some(version)
        })
    }

    /// Called under the queue lock. A cancelled or paused job gets no new
    /// staging and keeps its accepted state.
    pub(crate) fn prepare(
        q: &mut crate::queue::Queue,
        queue_file: &Path,
        id: u64,
    ) -> io::Result<Option<(Self, OpenStage)>> {
        let Some(job) = q.get(id).filter(|_| q.is_running(id)) else {
            return Ok(None);
        };
        if let Some(record) = &job.local_staging {
            match record.open(&job.local) {
                Ok(directory) => {
                    directory.check_files()?;
                    return Ok(Some((record.clone(), directory)));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        let local = job.local.clone();
        let record = Self::create(&local)?;
        q.set_local_staging(id, Some(record.clone()));
        let opened = q.save(queue_file).and_then(|_| record.open(&local));
        match opened {
            Ok(directory) => Ok(Some((record, directory))),
            Err(e) => {
                if let Ok(parent_dir) = open_parent(&local) {
                    if record.open_at(&parent_dir).is_ok() {
                        let _ = fs::remove_dir(fd_path(&parent_dir).join(&record.name));
                    }
                }
                q.set_local_staging(id, None);
                Err(e)
            }
        }
    }

    pub(crate) fn create(destination: &Path) -> io::Result<Self> {
        let parent = open_parent(destination)?;
        let scratch = tempfile::Builder::new()
            .prefix(PREFIX)
            .rand_bytes(RANDOM_BYTES)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(fd_path(&parent))?;
        let path = scratch.keep();
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_dir() || fs::read_dir(&path)?.next().is_some() {
            return Err(invalid());
        }
        let stage = Self {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            device: meta.dev(),
            inode: meta.ino(),
            reconnect: None,
        };
        Ok(stage)
    }

    pub(crate) fn open(&self, destination: &Path) -> io::Result<OpenStage> {
        self.open_at(&open_parent(destination)?)
    }

    fn open_at(&self, parent_dir: &File) -> io::Result<OpenStage> {
        if !self.name.strip_prefix(PREFIX).is_some_and(|s| {
            s.len() == RANDOM_BYTES && s.bytes().all(|b| b.is_ascii_alphanumeric())
        }) {
            return Err(invalid());
        }
        let dir = open_dir_at(parent_dir, Path::new(&self.name))?;
        let m = dir.metadata()?;
        if m.dev() != self.device
            || m.ino() != self.inode
            || m.mode() & 0o077 != 0
            || m.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(invalid());
        }
        Ok(OpenStage(dir))
    }

    /// Unlink exact scratch entries. A file linked into the destination by a
    /// successful addition has two names here and removing ours is safe.
    /// Unexpected directory contents always survive.
    pub(crate) fn discard(&self, destination: &Path) {
        let result = (|| -> io::Result<()> {
            let parent_dir = open_parent(destination)?;
            let dir = self.open_at(&parent_dir)?;
            for name in FILES {
                match fs::remove_file(dir.path().join(name)) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    result => result?,
                }
            }
            self.open_at(&parent_dir)?;
            fs::remove_dir(fd_path(&parent_dir).join(&self.name))
        })();
        if let Err(e) = result {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!("could not clean up private download staging: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_network_retry_expires_on_restart_pause_or_another_partial() {
        use crate::queue::{Ask, Direction, Queue};
        let root = tempfile::tempdir().unwrap();
        let mut queue = Queue::new();
        let target = root.path().join("file");
        let id = queue.enqueue(
            Direction::Download,
            "home".into(),
            target.clone(),
            "/source".into(),
        );
        queue.claim_next();
        let mut stage = DownloadStage::create(&target).unwrap();
        let dir = stage.open(&target).unwrap();
        let part = dir.path().join("file.filepart");
        fs::write(&part, "abc").unwrap();
        stage.remember_cut(&dir);
        assert!(stage.reconnecting(&dir));
        let persisted = serde_json::to_vec(&stage).unwrap();
        let restored: DownloadStage = serde_json::from_slice(&persisted).unwrap();
        assert!(!restored.reconnecting(&dir));
        queue.set_local_staging(id, Some(stage.clone()));
        queue.ask(id, Ask::Pause).unwrap();
        queue.ask(id, Ask::Resume).unwrap();
        let job = queue.get(id).unwrap();
        assert!(!job.local_staging.as_ref().unwrap().reconnecting(&dir));
        let other = root.path().join("part");
        fs::write(&other, "xyz").unwrap();
        fs::rename(other, &part).unwrap();
        assert!(!stage.reconnecting(&dir));
    }

    #[test]
    fn stopping_before_staging_keeps_the_accepted_queue_state() {
        use crate::queue::{Direction, JobState, Queue};
        let root = tempfile::tempdir().unwrap();
        let mut q = Queue::new();
        let id = q.enqueue(
            Direction::Download,
            "host".into(),
            root.path().join("file"),
            "/remote".into(),
        );
        q.claim_next();
        q.set_state(id, JobState::Paused);
        let path = root.path().join("queue.json");
        assert!(DownloadStage::prepare(&mut q, &path, id).unwrap().is_none());
        assert_eq!(q.get(id).unwrap().state, JobState::Paused);
        q.remove(id);
        assert!(DownloadStage::prepare(&mut q, &path, id).unwrap().is_none());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_symlink_in_the_destination_ancestors_refuses_new_and_existing_staging() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("original");
        fs::create_dir(&original).unwrap();
        let stage = DownloadStage::create(&original.join("target")).unwrap();
        let alias = root.path().join("alias");
        symlink(&original, &alias).unwrap();
        assert!(DownloadStage::create(&alias.join("target")).is_err());
        assert!(stage.open(&alias.join("target")).is_err());
        stage.discard(&alias.join("target"));
        assert!(stage.open(&original.join("target")).is_ok());
    }

    #[test]
    fn a_replaced_directory_is_never_reopened_or_cleaned() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        let stage = DownloadStage::create(&target).unwrap();
        let path = root.path().join(&stage.name);
        let dir = stage.open(&target).unwrap();
        let moved = root.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        symlink(&moved, &path).unwrap();
        assert!(stage.open(&target).is_err());
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("file"), b"unrelated").unwrap();
        fs::write(dir.file(), b"pinned directory").unwrap();
        assert!(stage.open(&target).is_err());
        stage.discard(&target);
        assert_eq!(fs::read(path.join("file")).unwrap(), b"unrelated");
        assert_eq!(fs::read(moved.join("file")).unwrap(), b"pinned directory");
    }

    #[test]
    fn scratch_links_are_refused_and_cleanup_preserves_unexpected_contents() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        fs::write(&target, b"original").unwrap();
        let stage = DownloadStage::create(&target).unwrap();
        let dir = stage.open(&target).unwrap();
        let part = dir.path().join("file.filepart");
        symlink(&target, &part).unwrap();
        assert!(dir.check_files().is_err());
        fs::remove_file(&part).unwrap();
        fs::hard_link(&target, &part).unwrap();
        assert!(dir.check_files().is_err());
        fs::write(dir.path().join("user-file"), b"keep").unwrap();
        stage.discard(&target);
        assert_eq!(fs::read(target).unwrap(), b"original");
        assert_eq!(fs::read(dir.path().join("user-file")).unwrap(), b"keep");
        assert!(!part.exists());
    }
}
