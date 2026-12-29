// SPDX-License-Identifier: GPL-3.0-or-later
//! Checks made at the end of a transfer, before a replacement or a move's
//! removal. A name can refer to a different file after a network wait.

use owlery_transport::{Progress, RemoteVersion, Transport};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct LocalVersion {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl LocalVersion {
    pub(crate) fn length(self) -> u64 {
        self.length
    }

    pub(crate) fn read(path: &Path) -> io::Result<Option<Self>> {
        let m = match fs::symlink_metadata(path) {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                return Err(io::Error::other(
                    "choose a regular file, without a symbolic link",
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(Self::from_metadata(&m)))
    }

    pub(crate) fn from_metadata(m: &fs::Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            length: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}

/// A destination that has been checked and, when something is there, kept.
/// Everything slow about a commit has already happened by the time one of
/// these exists: [`publish`](Self::publish) only stats, saves the queue and
/// links or renames, so the queue lock can be held across it.
#[derive(Debug)]
pub(crate) struct Prepared {
    /// The exact file that may be replaced. `None` adds a name that must
    /// still be free.
    replacing: Option<LocalVersion>,
    kept: crate::snapshot::Kept,
    /// Refuse a symbolic link anywhere above the destination.
    real_parents: bool,
    /// The reviewed bytes, for a file small enough to hash again.
    rehash: Option<String>,
}

/// Up to this size a reviewed file is hashed once more at publish, under the
/// queue lock. A network mount can answer `stat` from its cache, and a
/// mapped page can change without touching the timestamps. Larger files rely
/// on their identity, as every manual replacement does.
const REHASH_LIMIT: u64 = 16 * 1024 * 1024;

const DESTINATION_CHANGED: &str =
    "The destination changed while copying. Refresh and review both versions before trying again.";

/// The slow half of a commit: hash and keep what is about to be replaced.
///
/// Holds no lock and publishes nothing. For a manual replacement the user
/// approved a specific existing pathname, so `prior` is the file they saw. A
/// `guard` names the reviewed bytes instead. An absent destination always
/// gets the atomic addition check.
pub(crate) fn prepare_download(
    snapshots: &crate::snapshot::Store,
    destination: &Path,
    guard: Option<&str>,
    prior: Option<LocalVersion>,
    keep_limit: u64,
) -> Result<Prepared, String> {
    let real_parents = guard.is_some() || prior.is_none();
    if real_parents {
        check_parents(destination)?;
    }
    let adding = guard.map_or(prior.is_none(), |g| g == crate::automation::EXPECT_ABSENT);
    if adding {
        return Ok(Prepared {
            replacing: None,
            kept: crate::snapshot::Kept::Nothing,
            real_parents,
            rehash: None,
        });
    }
    let read = || LocalVersion::read(destination).ok().flatten();
    // Read before hashing, so an edit made during the hash or the copy shows
    // as a different identity at publish.
    let version = read().ok_or(DESTINATION_CHANGED)?;
    match guard {
        Some(expected) => crate::automation::check_local_digest(destination, expected)?,
        None if prior != Some(version) => return Err(DESTINATION_CHANGED.into()),
        None => {}
    }
    let kept = snapshots.keep_within(destination, keep_limit);
    if let Some(reason) = kept.refusal("replacing it") {
        return Err(reason);
    }
    if matches!(kept, crate::snapshot::Kept::Nothing) {
        return Err("The destination vanished. Refresh and try again.".into());
    }
    let prepared = Prepared {
        replacing: Some(version),
        kept,
        real_parents,
        rehash: guard
            .filter(|_| version.length <= REHASH_LIMIT)
            .map(str::to_owned),
    };
    let copied_as_reviewed = match (guard, prepared.kept.id()) {
        (Some(expected), Some(id)) => {
            crate::edit::digest_of(&snapshots.path_of(&id)).as_deref() == Some(expected)
        }
        _ => true,
    };
    if !copied_as_reviewed || read() != Some(version) {
        prepared.discard(snapshots);
        return Err(DESTINATION_CHANGED.into());
    }
    Ok(prepared)
}

impl Prepared {
    /// The quick half. A queued job must persist its intent and the recovery
    /// copy in `before_change`, before either kind of file is published. The
    /// destination is checked again after that blocking write.
    ///
    /// An addition uses a hard link, whose existence check is atomic: a file
    /// appearing even after the last guard cannot be overwritten. For a
    /// replacement the unavoidable check/rename race is two local calls wide.
    pub(crate) fn publish(
        self,
        snapshots: &crate::snapshot::Store,
        staged: &Path,
        destination: &Path,
        before_change: impl FnOnce(Option<String>) -> Result<(), String>,
    ) -> Result<Option<String>, String> {
        let result = (|| {
            before_change(self.kept.id())?;
            if self.real_parents {
                check_parents(destination)?;
            }
            let Some(version) = self.replacing else {
                return fs::hard_link(staged, destination).map_err(|e| {
                    if e.kind() == io::ErrorKind::AlreadyExists {
                        "A file appeared at the destination. Nothing was replaced. Refresh and choose another name.".into()
                    } else {
                        format!("Could not add {} without replacing an existing file: {e}", destination.display())
                    }
                });
            };
            if let Some(expected) = &self.rehash {
                crate::automation::check_local_digest(destination, expected)?;
            }
            if !LocalVersion::read(destination).is_ok_and(|now| now == Some(version)) {
                return Err(DESTINATION_CHANGED.into());
            }
            fs::rename(staged, destination)
                .map_err(|e| format!("Could not replace {}: {e}", destination.display()))
        })();
        match result {
            Ok(()) => Ok(self.kept.id()),
            Err(reason) => {
                self.discard(snapshots);
                Err(reason)
            }
        }
    }

    /// Nothing was replaced, so there is nothing to undo.
    pub(crate) fn discard(self, snapshots: &crate::snapshot::Store) {
        if let Some(id) = self.kept.id() {
            snapshots.forget(&id);
        }
    }
}

fn check_parents(destination: &Path) -> Result<(), String> {
    for parent in destination
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
    {
        let metadata = fs::symlink_metadata(parent)
            .map_err(|e| format!("Could not check the destination folder: {e}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("The local destination folder changed or became a symbolic link; nothing was replaced".into());
        }
    }
    Ok(())
}

/// No async yield between checking the pathname and unlinking it. This
/// catches an editor's atomic save even if it preserved size and mtime.
pub(crate) fn remove_local(path: &Path, original: Option<LocalVersion>) -> Result<(), String> {
    let parent = crate::download_stage::open_parent(path)
        .map_err(|e| format!("could not verify the original folder: {e}"))?;
    let pinned = crate::download_stage::fd_path(&parent)
        .join(path.file_name().ok_or("missing source filename")?);
    let now =
        LocalVersion::read(&pinned).map_err(|e| format!("could not check the original: {e}"))?;
    if original.is_none() || now != original {
        return Err("the original changed. Refresh and check the file before removing it.".into());
    }
    fs::remove_file(pinned).map_err(|e| format!("could not remove {}: {e}", path.display()))
}

/// Syncing the file alone cannot make its newly published name durable.
/// Before removing a server original, pin and sync the destination
/// directory, then recheck the name in both the pinned and visible path.
pub(crate) fn confirm_download(path: &Path, version: LocalVersion) -> Result<(), String> {
    let failed = |e| {
        format!("Could not confirm the download was saved to disk. The server original was kept. Check the destination drive. {e}")
    };
    let parent = crate::download_stage::open_parent(path).map_err(failed)?;
    let pinned = crate::download_stage::fd_path(&parent);
    // open_parent returns O_PATH, which cannot itself be fsynced.
    fs::File::open(&pinned)
        .and_then(|dir| dir.sync_all())
        .map_err(failed)?;
    let file = pinned.join(path.file_name().ok_or("Missing download filename.")?);
    if LocalVersion::read(&file).map_err(failed)? != Some(version)
        || LocalVersion::read(path).map_err(failed)? != Some(version)
    {
        return Err(
            "The download changed. The server original was kept. Check both folders.".into(),
        );
    }
    Ok(())
}

/// Keep the selected inode open for the entire upload, including
/// protocol-specific reopens. No component may redirect the operation.
pub(crate) fn open_source(path: &Path) -> io::Result<fs::File> {
    use rustix::fs::{openat, Mode, OFlags};
    let parent = crate::download_stage::open_parent(path)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing source filename"))?;
    let file = fs::File::from(openat(
        &parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("choose a regular file"));
    }
    Ok(file)
}

pub(crate) fn regular(path: &Path, length: u64) -> io::Result<fs::File> {
    let file = open_source(path)?;
    if file.metadata()?.len() != length {
        return Err(io::Error::other("a file changed while copying"));
    }
    Ok(file)
}

/// Hash exactly one version. Sync previews, edit checks and guarded
/// deletes must never leave an extra copy in a temporary folder.
pub(crate) async fn digest_remote(
    t: &mut dyn Transport,
    remote: &str,
    length: u64,
    progress: &mut Progress<'_>,
) -> Result<(String, RemoteVersion), owlery_transport::TransportError> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    let version = t
        .read_checked(
            remote,
            owlery_transport::ReadCheck::Inspect(&mut |chunk| digest.update(chunk)),
            length,
            progress,
        )
        .await?
        .ok_or_else(|| owlery_transport::TransportError::Changed {
            path: remote.into(),
        })?;
    Ok((format!("{:x}", digest.finalize()), version))
}

/// A second read costs bandwidth, but SFTP timestamps have only whole
/// seconds and some servers send none. Never delete a same-size edit on
/// that evidence. Read from byte zero without creating another file.
/// Recheck the path after reading through the pinned local descriptor.
pub(crate) async fn verify_remote(
    t: &mut dyn Transport,
    remote: &str,
    local: &Path,
    length: u64,
    progress: &mut Progress<'_>,
) -> Result<(LocalVersion, RemoteVersion), String> {
    let changed = "The files changed or no longer match. Refresh and compare both versions.";
    let failed = |e| format!("could not check both versions: {e}");
    let original = LocalVersion::read(local).map_err(failed)?.ok_or(changed)?;
    if original.length != length {
        return Err(changed.into());
    }
    let file = regular(local, length).map_err(failed)?;
    let version = t
        .matches_file(remote, file, length, progress)
        .await
        .map_err(|e| {
            format!(
                "could not verify the server copy. {}",
                owlery_transport::plain(&e)
            )
        })?
        .ok_or(changed)?;
    if LocalVersion::read(local).map_err(failed)? != Some(original) {
        return Err(changed.into());
    }
    Ok((original, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit_guarded_download(
        snapshots: &crate::snapshot::Store,
        staged: &Path,
        destination: &Path,
        expected: &str,
        keep_limit: u64,
        before_change: impl FnOnce(Option<String>) -> Result<(), String>,
    ) -> Result<Option<String>, String> {
        prepare_download(snapshots, destination, Some(expected), None, keep_limit)?.publish(
            snapshots,
            staged,
            destination,
            before_change,
        )
    }

    /// The hash and the kept copy are made without the queue lock, so an
    /// editor has a real window before the rename. Same size, and saved in
    /// place, so only the identity check can see it.
    #[test]
    fn an_edit_between_preparing_and_publishing_is_never_replaced() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("destination");
        let staged = root.path().join("completed-download");
        let history = root.path().join("history");
        let snapshots = crate::snapshot::Store::new(history.clone());
        for guarded in [true, false] {
            fs::write(&local, "before").unwrap();
            fs::write(&staged, "downloaded").unwrap();
            let expected = crate::edit::digest_of(&local).unwrap();
            let prior = LocalVersion::read(&local).unwrap();
            let prepared = prepare_download(
                &snapshots,
                &local,
                guarded.then_some(expected.as_str()),
                prior,
                1024,
            )
            .unwrap();
            assert_eq!(fs::read_dir(&history).unwrap().count(), 1);
            std::thread::sleep(std::time::Duration::from_millis(20));
            fs::write(&local, "edited").unwrap();
            assert!(prepared
                .publish(&snapshots, &staged, &local, |_| Ok(()))
                .is_err());
            assert_eq!(fs::read_to_string(&local).unwrap(), "edited");
            assert_eq!(
                fs::read_dir(&history).unwrap().count(),
                0,
                "a refused replacement keeps no copy"
            );
        }
    }

    #[test]
    fn a_failed_queue_save_publishes_nothing_and_keeps_no_copy() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("destination");
        let staged = root.path().join("completed-download");
        let history = root.path().join("history");
        let snapshots = crate::snapshot::Store::new(history.clone());
        fs::write(&local, "old").unwrap();
        fs::write(&staged, "new").unwrap();
        let expected = crate::edit::digest_of(&local).unwrap();
        assert!(
            commit_guarded_download(&snapshots, &staged, &local, &expected, 1024, |id| {
                assert!(id.is_some(), "the queue must learn which copy to keep");
                Err("disk full".into())
            })
            .is_err()
        );
        assert_eq!(fs::read_to_string(&local).unwrap(), "old");
        assert_eq!(fs::read_dir(&history).unwrap().count(), 0);
    }

    #[test]
    fn guarded_download_refuses_a_local_edit_made_while_bytes_were_arriving() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("destination");
        let staged = root.path().join("completed-download");
        let snapshots = crate::snapshot::Store::new(root.path().join("history"));
        std::fs::write(&local, "before download").unwrap();
        let expected = crate::edit::digest_of(&local).unwrap();
        std::fs::write(&staged, "downloaded version").unwrap();
        std::fs::write(&local, "saved during download").unwrap();
        assert!(
            commit_guarded_download(&snapshots, &staged, &local, &expected, 1024, |_| Ok(()))
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(&local).unwrap(),
            "saved during download"
        );
    }

    #[test]
    fn guarded_download_addition_cannot_clobber_a_late_destination() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("destination");
        let staged = root.path().join("completed-download");
        let snapshots = crate::snapshot::Store::new(root.path().join("history"));
        std::fs::write(&staged, "downloaded version").unwrap();
        std::fs::write(&local, "created during download").unwrap();
        assert!(commit_guarded_download(
            &snapshots,
            &staged,
            &local,
            crate::automation::EXPECT_ABSENT,
            1024,
            |_| Ok(())
        )
        .is_err());
        assert_eq!(
            std::fs::read_to_string(&local).unwrap(),
            "created during download"
        );
        std::fs::remove_file(&local).unwrap();
        assert_eq!(
            commit_guarded_download(
                &snapshots,
                &staged,
                &local,
                crate::automation::EXPECT_ABSENT,
                1024,
                |_| Ok(())
            )
            .unwrap(),
            None
        );
        std::fs::remove_file(&staged).unwrap();
        assert_eq!(
            std::fs::read_to_string(&local).unwrap(),
            "downloaded version"
        );
    }

    #[test]
    fn guarded_download_keeps_exactly_the_version_it_replaces() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("destination");
        let staged = root.path().join("completed-download");
        let snapshots = crate::snapshot::Store::new(root.path().join("history"));
        std::fs::write(&local, "old").unwrap();
        std::fs::write(&staged, "new").unwrap();
        let expected = crate::edit::digest_of(&local).unwrap();
        let kept =
            commit_guarded_download(&snapshots, &staged, &local, &expected, 1024, |_| Ok(()))
                .unwrap()
                .unwrap();
        assert_eq!(
            std::fs::read_to_string(snapshots.path_of(&kept)).unwrap(),
            "old"
        );
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "new");
        std::fs::write(&staged, "another").unwrap();
        let expected = crate::edit::digest_of(&local).unwrap();
        assert_eq!(
            commit_guarded_download(&snapshots, &staged, &local, &expected, 0, |_| Ok(())).unwrap(),
            None
        );
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "another");
    }

    #[test]
    fn a_download_move_requires_the_published_name_to_still_refer_to_the_copy() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("download");
        fs::write(&local, b"data").unwrap();
        let version = LocalVersion::read(&local).unwrap().unwrap();
        confirm_download(&local, version).unwrap();
        let other = root.path().join("other");
        fs::write(&other, b"edit").unwrap();
        fs::rename(&other, &local).unwrap();
        assert!(confirm_download(&local, version).is_err());
        assert_eq!(fs::read(&local).unwrap(), b"edit");
    }

    #[test]
    fn an_edit_or_a_link_cannot_be_removed_as_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        fs::write(&source, "a").unwrap();
        let original = LocalVersion::read(&source).unwrap();
        fs::write(&source, "edited").unwrap();
        assert!(remove_local(&source, original).is_err());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        assert!(remove_local(&link, original).is_err());
        assert!(regular(&link, 6).is_err());
        assert_eq!(fs::read(source).unwrap(), b"edited");
        assert!(link.is_symlink());
    }
}
