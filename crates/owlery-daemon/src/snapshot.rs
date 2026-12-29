// SPDX-License-Identifier: GPL-3.0-or-later

//! Keeping what was there before it was replaced.
//!
//! The safety rails in one sentence: before Owlery overwrites a
//! file, it puts the old one somewhere. That is what turns "replacing a file is
//! permanent" into a sentence the conflict dialog no longer has to say, and it
//! is the "versions of everything you edited on prod" the brainstorm asked for.
//!
//! Snapshots are plain files under `$XDG_STATE_HOME/owlery/snapshots`, one per
//! operation, named by an id the journal records. Not content-addressed: sharing
//! one file between two journal entries would make pruning a refcount problem,
//! and a duplicate copy of a file somebody is about to lose is a cheap thing to
//! buy correctness with.
//!
//! **There is a size limit, and it is a real one.** Copying a four-gigabyte file
//! before overwriting it would turn a transfer into a disk-filling event, so
//! above [`MAX_SNAPSHOT_BYTES`] nothing is kept and the operation is recorded as
//! not undoable. Silently keeping nothing while implying otherwise would be
//! worse than not having the feature.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Above this, keep nothing. Big enough for source trees, configuration and
/// the things people actually edit on a server; small enough that a stray
/// database dump cannot fill a home directory.
///
/// This is the *default* — the settings screen can raise it, lower it, or set
/// it to zero. Defined from `owlery_settings` rather than repeated here, so the
/// number the engine uses and the number the settings screen shows cannot
/// disagree.
pub const MAX_SNAPSHOT_BYTES: u64 = owlery_settings::DEFAULT_KEEP_MB * 1024 * 1024;

/// Snapshots older than this are pruned even if the journal still mentions
/// them. An undo is a "wait, no" reflex measured in minutes; a month is already
/// far past the point where restoring silently would be a surprise rather than
/// a rescue.
const KEEP_FOR: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 60 * 60);

/// How long an unreferenced snapshot is kept anyway. See [`Store::prune`]: a
/// day, because the gap it covers is one transfer long, and a transfer can take
/// hours.
const ORPHAN_GRACE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// The most the whole store may hold before its oldest versions go.
///
/// Age alone did not bound it: an automation replacing a large, often-changing
/// file every minute keeps a version per run, and a daemon that is never
/// restarted kept them all for a month (2026-12-09). Over this, the oldest go
/// first, referenced or not — an undo of something that old then says it is no
/// longer kept, which is the answer it already gives past [`KEEP_FOR`].
const STORE_CEILING: u64 = 4 * 1024 * 1024 * 1024;

/// Nothing younger than this is evicted for space, so a version taken for a
/// transfer still running is never the one that goes.
const EVICT_AFTER: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// What happened when we tried to keep a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kept {
    /// Kept, under this id.
    Yes(String),
    /// Too large to keep. Carries the size so a caller can say why.
    TooBig(u64),
    /// Nothing was there to keep — the destination was empty.
    Nothing,
    /// The file is there, and copying it failed. Carries why.
    ///
    /// Not [`Kept::Nothing`]. The two used to be one answer, so an unreadable
    /// file, a full state directory or a fetch the connection dropped all read
    /// as "landed somewhere empty", and the delete or overwrite went ahead with
    /// no copy and no warning. Every caller that destroys something refuses on
    /// this (invariants 7 and 10).
    Failed(String),
}

impl Kept {
    /// The sentence a refused job shows, when the copy could not be made.
    #[must_use]
    pub fn refusal(&self, doing: &str) -> Option<String> {
        match self {
            Kept::Failed(why) => Some(format!(
                "Could not keep a copy before {doing} ({why}), so nothing was changed. \
                 Check file permissions and free space before trying again."
            )),
            _ => None,
        }
    }
}

impl Kept {
    /// The id, if one was kept. What the journal records.
    #[must_use]
    pub fn id(&self) -> Option<String> {
        match self {
            Kept::Yes(id) => Some(id.clone()),
            _ => None,
        }
    }
}

/// The directory of kept files.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
    /// Copies this daemon has taken and not forgotten. A copy is taken before
    /// its transfer and named in the journal only after the commit, so until
    /// then nothing references it; pruning must not take it however old or
    /// big it is, or a slow overwrite loses its undo (2026-12-09). Shared by
    /// every clone, since the engine takes copies and `main` prunes.
    taken: std::sync::Arc<std::sync::Mutex<HashSet<String>>>,
}

/// A snapshot download can be dropped during any network wait. Until
/// the caller accepts it, this owns the reservation and all its files.
pub(crate) struct Pending<'a> {
    store: &'a Store,
    id: Option<String>,
    path: PathBuf,
}

impl Pending<'_> {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn keep(mut self) -> Kept {
        Kept::Yes(self.id.take().expect("live reservation"))
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.store.forget(&id);
            for extension in ["filepart", "filepart.http-etag"] {
                let _ = std::fs::remove_file(self.path.with_extension(extension));
            }
        }
    }
}

impl Store {
    #[must_use]
    pub fn new(dir: PathBuf) -> Store {
        Store {
            dir,
            taken: std::sync::Arc::default(),
        }
    }

    /// Where the daemon keeps them.
    pub fn default_store() -> anyhow::Result<Store> {
        Ok(Store::new(crate::service::state_dir()?.join("snapshots")))
    }

    pub(crate) fn pending(&self) -> std::io::Result<Pending<'_>> {
        let (id, path) = self.reserve()?;
        Ok(Pending {
            store: self,
            id: Some(id),
            path,
        })
    }

    /// A fresh id, and the path to write it at.
    ///
    /// Split from the copying so a caller that has to *fetch* the old bytes —
    /// an upload replacing a remote file has to download it first — can stream
    /// straight into the store rather than through a second temporary file.
    pub fn reserve(&self) -> std::io::Result<(String, PathBuf)> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let id = new_id();
        let path = self.dir.join(&id);
        if let Ok(mut taken) = self.taken.lock() {
            taken.insert(id.clone());
        }
        Ok((id, path))
    }

    /// Copy a local file into the store, at the default limit.
    pub fn keep(&self, src: &Path) -> Kept {
        self.keep_within(src, MAX_SNAPSHOT_BYTES)
    }

    /// Copy a local file into the store, keeping nothing above `limit`.
    ///
    /// `Nothing` when the path does not exist, which is the common case: most
    /// transfers land somewhere empty.
    ///
    /// The limit is a parameter rather than a field so the caller can read the
    /// user's current setting at the moment of the overwrite — and so the tests
    /// can name a boundary without going anywhere near the developer's own
    /// config file.
    pub fn keep_within(&self, src: &Path, limit: u64) -> Kept {
        let meta = match std::fs::symlink_metadata(src) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Kept::Nothing,
            Err(e) => return Kept::Failed(e.to_string()),
        };
        if meta.is_dir() {
            return Kept::Nothing;
        }
        if !meta.is_file() {
            return Kept::Failed("choose a regular file without a symbolic link".into());
        }
        if meta.len() > limit {
            return Kept::TooBig(meta.len());
        }
        let (id, path) = match self.reserve() {
            Ok(reserved) => reserved,
            Err(e) => return Kept::Failed(format!("the kept-versions folder: {e}")),
        };
        match copy_regular(src, &path, meta.len()) {
            Ok(_) => Kept::Yes(id),
            Err(e) => {
                tracing::warn!("could not keep a copy of {}: {e}", src.display());
                if let Ok(mut taken) = self.taken.lock() {
                    taken.remove(&id);
                }
                Kept::Failed(e.to_string())
            }
        }
    }

    /// The file holding snapshot `id`.
    #[must_use]
    pub fn path_of(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    /// Throw away a copy we took and then did not need.
    ///
    /// The one caller is a delete that fetched the file and was then refused by
    /// the server: the file is still there, so the copy is holding disk for a
    /// version nobody lost. Leaving it to pruning would let a server that
    /// refuses every delete fill the store one attempt at a time.
    pub fn forget(&self, id: &str) {
        if let Ok(mut taken) = self.taken.lock() {
            taken.remove(id);
        }
        let path = self.path_of(id);
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(id, "could not drop an unneeded kept version: {e}");
            }
        }
    }

    /// Whether a snapshot is still on disk.
    #[must_use]
    pub fn has(&self, id: &str) -> bool {
        self.path_of(id).is_file()
    }

    /// Put a snapshot back at `dst` without keeping a second version.
    pub fn restore(&self, id: &str, dst: &Path) -> Result<u64, String> {
        let (bytes, replaced) = self.restore_and_keep(id, dst, 0, false)?;
        if let Some(previous) = replaced {
            self.forget(&previous);
        }
        Ok(bytes)
    }

    /// Stage the restore privately, then keep exactly the version replaced.
    /// An unrelated sibling such as `report.owlery-restore` belongs to the
    /// user. As with a download, a late change must stop the replacement.
    pub(crate) fn restore_and_keep(
        &self,
        id: &str,
        dst: &Path,
        limit: u64,
        free_only: bool,
    ) -> Result<(u64, Option<String>), String> {
        use crate::download_stage::DownloadStage;
        use crate::transfer_check::{prepare_download, LocalVersion};
        let src = self.path_of(id);
        let source = LocalVersion::read(&src)
            .ok()
            .flatten()
            .ok_or("That version is no longer kept.")?;
        let prior = LocalVersion::read(dst)
            .map_err(|e| format!("Could not check {} before restoring it: {e}", dst.display()))?;
        if free_only && prior.is_some() {
            return Err("A file already exists at that name. Move it aside, then restore the previous version from History.".into());
        }
        let stage = DownloadStage::create(dst).map_err(|e| {
            format!("Could not prepare the restore in the original folder: {e}. Check that the folder still exists and is writable.")
        })?;
        let result = (|| {
            let dir = stage
                .open(dst)
                .map_err(|e| format!("Could not open the restore folder: {e}"))?;
            let staged = dir.file();
            let bytes = copy_regular(&src, &staged, source.length())
                .map_err(|e| format!("Could not copy the kept version: {e}"))?;
            if LocalVersion::read(&src).ok().flatten() != Some(source)
                || stage.open(dst).and_then(|d| d.check_files()).is_err()
            {
                return Err(
                    "The saved version or destination changed. Refresh History and try again."
                        .into(),
                );
            }
            let replaced = prepare_download(self, dst, None, prior, limit)?.publish(
                self,
                &staged,
                dst,
                |_| Ok(()),
            )?;
            Ok((bytes, replaced))
        })();
        stage.discard(dst);
        result
    }

    /// Delete snapshots nothing refers to any more, and anything past its age.
    ///
    /// `referenced` is `None` when the journal could not be read cleanly
    /// ([`crate::journal::Journal::referenced_snapshots`]). A torn line may be
    /// the only mention of a kept version, so only age decides then. That costs
    /// disk for at most [`KEEP_FOR`]. The other way cost the version.
    ///
    /// An orphan younger than [`ORPHAN_GRACE`] is kept as well. A snapshot is
    /// taken *before* the transfer that replaces its file, and the journal line
    /// naming it is written *after* the commit, so a daemon that dies in between
    /// leaves the only copy of the replaced file unreferenced. Pruning it at the
    /// restart a few seconds later is exactly the loss the snapshot exists to
    /// prevent.
    ///
    /// Past [`STORE_CEILING`] in total, the oldest go until it fits, never one
    /// younger than [`EVICT_AFTER`].
    ///
    /// Returns how many went. Called at startup and then hourly. Neither
    /// rule removes a copy this daemon took that the journal does not name
    /// yet: that is a transfer still under way, however long it takes.
    pub fn prune(&self, referenced: Option<&HashSet<String>>, queued: &HashSet<String>) -> usize {
        self.prune_within(referenced, queued, STORE_CEILING)
    }

    fn prune_within(
        &self,
        referenced: Option<&HashSet<String>>,
        queued: &HashSet<String>,
        ceiling: u64,
    ) -> usize {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        let taken = self.taken.lock().map(|t| t.clone()).unwrap_or_default();
        let mut removed = 0;
        let mut staying = Vec::new();
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            // A paused or recovering job needs its own baseline even
            // after a restart, when the in-memory set of reservations is empty.
            if queued.contains(&name) {
                continue;
            }
            // Unknown age is young: a file whose time cannot be read is not
            // one to delete on a guess.
            let age = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .unwrap_or_default();
            let unreferenced = referenced.is_some_and(|r| !r.contains(&name));
            let stale = age > KEEP_FOR;
            // A transfer under way (see `taken`). Bounded by `KEEP_FOR`, so a
            // copy whose transfer failed without forgetting it is not held
            // for the daemon's whole life.
            if unreferenced && taken.contains(&name) && !stale {
                continue;
            }
            let orphaned = unreferenced && age > ORPHAN_GRACE;
            if orphaned || stale {
                if std::fs::remove_file(entry.path()).is_ok() {
                    removed += 1;
                }
                continue;
            }
            let len = entry.metadata().map_or(0, |m| m.len());
            staying.push((age, len, entry.path()));
        }
        let mut total: u64 = staying.iter().map(|(_, len, _)| len).sum();
        // Oldest first.
        staying.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (age, len, path) in staying {
            if total <= ceiling || age < EVICT_AFTER {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
                total -= len;
            }
        }
        removed
    }

    /// Total bytes held, for diagnostics and for a UI that should be able to
    /// say what this is costing.
    #[must_use]
    pub fn size(&self) -> u64 {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(std::fs::Metadata::is_file)
            .map(|m| m.len())
            .sum()
    }
}

/// Both the snapshot and the restore use fresh files. Open the source
/// without following links and copy at most the size we agreed to keep.
fn copy_regular(src: &Path, dst: &Path, length: u64) -> std::io::Result<u64> {
    use std::fs::{File, Permissions};
    use std::io::{self, Read};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = crate::transfer_check::regular(src, length)?;
    let mode = file.metadata()?.permissions().mode() & 0o777;
    let mut output = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;
    let result = (|| {
        let copied = io::copy(&mut file.take(length), &mut output)?;
        if copied != length {
            return Err(io::Error::other(
                "the file changed while it was being copied",
            ));
        }
        output.set_permissions(Permissions::from_mode(mode))?;
        output.sync_all()?;
        Ok(copied)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(dst);
    }
    result
}

/// A name no two snapshots will share.
///
/// Nanoseconds plus a counter: the clock alone repeats when two operations land
/// in the same tick, and a collision here means one file overwriting another
/// user's only copy of something.
fn new_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:x}-{n:x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn store(dir: &tempfile::TempDir) -> Store {
        Store::new(dir.path().join("snapshots"))
    }

    fn file(dir: &tempfile::TempDir, name: &str, contents: &[u8]) -> PathBuf {
        let path = dir.path().join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(contents).unwrap();
        path
    }

    #[test]
    fn a_cancelled_snapshot_read_removes_its_partial_and_http_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let pending = store.pending().unwrap();
        let path = pending.path().to_owned();
        let partial = path.with_extension("filepart");
        let etag = path.with_extension("filepart.http-etag");
        std::fs::write(&path, "done").unwrap();
        std::fs::write(&partial, "half").unwrap();
        std::fs::write(&etag, "a private HTTP path and version").unwrap();
        drop(pending);
        assert!(!path.exists());
        assert!(!partial.exists());
        assert!(!etag.exists());
        assert!(store.taken.lock().unwrap().is_empty());
    }

    #[test]
    fn a_kept_file_comes_back_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let original = file(&dir, "app.js", b"THE ORIGINAL BYTES");

        let Kept::Yes(id) = s.keep(&original) else {
            panic!("a small existing file should be kept")
        };
        assert!(s.has(&id));

        // Something else replaces it, as a transfer would.
        std::fs::write(&original, b"REPLACED").unwrap();
        s.restore(&id, &original).expect("restore");
        assert_eq!(std::fs::read(&original).unwrap(), b"THE ORIGINAL BYTES");
    }

    #[test]
    fn nothing_at_the_destination_is_kept_as_nothing() {
        // The common case: most transfers land somewhere empty, and there is no
        // version to keep.
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            store(&dir).keep(&dir.path().join("not-here")),
            Kept::Nothing
        );
    }

    #[test]
    fn a_directory_is_not_a_version_of_anything() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("folder");
        std::fs::create_dir(&sub).unwrap();
        assert_eq!(store(&dir).keep(&sub), Kept::Nothing);
    }

    #[test]
    fn a_file_too_big_to_keep_says_so_rather_than_pretending() {
        // Copying four gigabytes before overwriting would turn a transfer into
        // a disk-filling event. Saying nothing while keeping nothing would be
        // worse than not having the feature at all.
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path().join("snapshots"));
        let big = file(&dir, "big.bin", b"x");
        // Rather than writing 256 MB, check the boundary logic directly.
        let f = std::fs::OpenOptions::new().write(true).open(&big).unwrap();
        f.set_len(MAX_SNAPSHOT_BYTES + 1).unwrap();
        drop(f);

        match s.keep(&big) {
            Kept::TooBig(n) => assert_eq!(n, MAX_SNAPSHOT_BYTES + 1),
            other => panic!("expected TooBig, got {other:?}"),
        }
        // ...and nothing was written for it.
        assert_eq!(s.size(), 0);
    }

    #[test]
    fn a_file_exactly_at_the_limit_is_still_kept() {
        // Boundaries are where off-by-ones live, and this one decides whether a
        // user's file is recoverable.
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let at_limit = file(&dir, "edge.bin", b"x");
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&at_limit)
            .unwrap();
        f.set_len(MAX_SNAPSHOT_BYTES).unwrap();
        drop(f);
        assert!(matches!(s.keep(&at_limit), Kept::Yes(_)));
    }

    #[test]
    fn two_snapshots_never_share_a_name() {
        // A collision means one file overwriting another user's only copy of
        // something. The clock alone repeats within a tick.
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let a = file(&dir, "a", b"one");
        let ids: HashSet<String> = (0..50).filter_map(|_| s.keep(&a).id()).collect();
        assert_eq!(ids.len(), 50, "every snapshot needs its own name");
    }

    #[test]
    fn restoring_something_no_longer_kept_is_an_error_not_an_empty_file() {
        // The failure that would otherwise write zero bytes over the file the
        // user was trying to rescue.
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let target = file(&dir, "app.js", b"CURRENT");
        assert!(s.restore("no-such-snapshot", &target).is_err());
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"CURRENT",
            "a failed restore must not touch the destination"
        );
    }

    #[test]
    fn two_restores_in_one_directory_do_not_share_a_staging_file() {
        // `with_extension` replaces the last extension, so `app.js` and
        // `app.css` both staged as `app.owlery-restore` — two undos in one
        // directory writing over each other, and a compound extension like
        // `app.tar.gz` losing its `.gz`.
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let js = file(&dir, "app.js", b"JS ORIGINAL");
        let css = file(&dir, "app.css", b"CSS ORIGINAL");
        let tar = file(&dir, "app.tar.gz", b"TAR ORIGINAL");
        let (a, b, c) = (
            s.keep(&js).id().unwrap(),
            s.keep(&css).id().unwrap(),
            s.keep(&tar).id().unwrap(),
        );

        std::fs::write(&js, b"x").unwrap();
        std::fs::write(&css, b"x").unwrap();
        std::fs::write(&tar, b"x").unwrap();
        s.restore(&a, &js).unwrap();
        s.restore(&b, &css).unwrap();
        s.restore(&c, &tar).unwrap();

        assert_eq!(std::fs::read(&js).unwrap(), b"JS ORIGINAL");
        assert_eq!(std::fs::read(&css).unwrap(), b"CSS ORIGINAL");
        assert_eq!(std::fs::read(&tar).unwrap(), b"TAR ORIGINAL");
        assert!(dir.path().join("app.tar.gz").is_file(), "the name survives");
    }

    #[test]
    fn a_restore_leaves_a_users_similarly_named_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let doc = file(&dir, "notes", b"original");
        let id = s.keep(&doc).id().unwrap();
        let sibling = file(&dir, "notes.owlery-restore", b"different project");
        std::fs::write(&doc, b"replacement").unwrap();
        s.restore(&id, &doc).unwrap();
        assert_eq!(std::fs::read(&doc).unwrap(), b"original");
        assert_eq!(std::fs::read(&sibling).unwrap(), b"different project");
    }

    #[test]
    fn a_restore_never_recreates_a_removed_parent_or_replaces_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let doc = file(&dir, "notes", b"original");
        let id = s.keep(&doc).id().unwrap();
        let folder = dir.path().join("gone");
        assert!(s.restore(&id, &folder.join("notes")).is_err());
        assert!(!folder.exists());
        let link = dir.path().join("linked");
        std::os::unix::fs::symlink(&doc, &link).unwrap();
        assert!(s.restore(&id, &link).is_err());
        assert!(link.is_symlink());
    }

    #[test]
    fn a_restore_leaves_no_staging_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let original = file(&dir, "app.js", b"ORIGINAL");
        let Kept::Yes(id) = s.keep(&original) else {
            panic!("kept")
        };
        s.restore(&id, &original).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("owlery-restore"))
            .collect();
        assert!(leftovers.is_empty(), "staging file left behind");
    }

    /// Backdate a kept file, so a test can be about age without waiting.
    fn age(s: &Store, id: &str, by: std::time::Duration) {
        let f = std::fs::File::options()
            .write(true)
            .open(s.path_of(id))
            .unwrap();
        f.set_modified(std::time::SystemTime::now() - by).unwrap();
    }

    const HOUR: std::time::Duration = std::time::Duration::from_secs(60 * 60);

    #[test]
    fn pruning_removes_what_nothing_refers_to_and_keeps_what_does() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let a = file(&dir, "a", b"one");
        let keep = s.keep(&a).id().unwrap();
        let drop_me = s.keep(&a).id().unwrap();
        age(&s, &keep, 48 * HOUR);
        age(&s, &drop_me, 48 * HOUR);

        let referenced = HashSet::from([keep.clone()]);
        // Pruned by a later daemon: the one that took them would still be
        // protecting `drop_me` as a transfer under way.
        let s = store(&dir);
        assert_eq!(s.prune(Some(&referenced), &HashSet::new()), 1);
        assert!(s.has(&keep), "the journal still refers to this one");
        assert!(!s.has(&drop_me), "nothing refers to this one");
    }

    #[test]
    fn a_file_that_cannot_be_copied_is_a_failure_not_an_absence() {
        // "Nothing there" lets the replace go ahead. A file that is there and
        // could not be copied must say so, or the delete loses it.
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let a = file(&dir, "a", b"one");
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&a).is_ok() {
            return; // root
        }
        assert!(matches!(s.keep(&a), Kept::Failed(_)), "{:?}", s.keep(&a));
        assert_eq!(s.keep(&dir.path().join("absent")), Kept::Nothing);
        assert_eq!(s.size(), 0, "and the failed copy leaves nothing behind");
    }

    #[test]
    fn a_young_orphan_survives_the_restart_after_a_crash() {
        // Taken before the transfer, journalled after the commit: a daemon that
        // died in between restarts with the only copy of the replaced file
        // unreferenced. It must still be there.
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let a = file(&dir, "a", b"one");
        let young = s.keep(&a).id().unwrap();
        age(&s, &young, HOUR);
        assert_eq!(s.prune(Some(&HashSet::new()), &HashSet::new()), 0);
        assert!(s.has(&young));
    }

    #[test]
    fn a_journal_that_cannot_say_prunes_by_age_alone() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let a = file(&dir, "a", b"one");
        let orphan = s.keep(&a).id().unwrap();
        let ancient = s.keep(&a).id().unwrap();
        age(&s, &orphan, 48 * HOUR);
        age(&s, &ancient, KEEP_FOR + HOUR);
        assert_eq!(s.prune(None, &HashSet::new()), 1);
        assert!(s.has(&orphan), "maybe the torn line was the one naming it");
        assert!(!s.has(&ancient), "past its age either way");
    }

    #[test]
    fn a_store_over_its_ceiling_loses_its_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let a = file(&dir, "a", &[b'x'; 100]);
        let oldest = s.keep(&a).id().unwrap();
        let older = s.keep(&a).id().unwrap();
        let newest = s.keep(&a).id().unwrap();
        let in_flight = s.keep(&a).id().unwrap();
        age(&s, &oldest, 4 * HOUR);
        age(&s, &older, 3 * HOUR);
        age(&s, &newest, 2 * HOUR);
        let all = HashSet::from([
            oldest.clone(),
            older.clone(),
            newest.clone(),
            in_flight.clone(),
        ]);
        assert_eq!(s.prune_within(Some(&all), &HashSet::new(), 250), 2);
        assert!(!s.has(&oldest) && !s.has(&older));
        assert!(s.has(&newest), "under the ceiling once the two oldest went");
        assert!(s.has(&in_flight));

        // Too young to evict, even over the ceiling.
        assert_eq!(s.prune_within(Some(&all), &HashSet::new(), 0), 1);
        assert!(
            s.has(&in_flight),
            "a version taken this hour is never evicted"
        );
    }

    #[test]
    fn a_paused_job_keeps_its_snapshot_after_restart_even_over_the_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        let original = file(&dir, "a", b"before");
        let id = store(&dir).keep(&original).id().unwrap();
        let fresh = store(&dir);
        age(&fresh, &id, 3 * HOUR);
        let queued = HashSet::from([id.clone()]);
        assert_eq!(fresh.prune_within(Some(&HashSet::new()), &queued, 0), 0);
        age(&fresh, &id, KEEP_FOR + HOUR);
        assert_eq!(fresh.prune_within(None, &queued, 0), 0);
        assert!(fresh.has(&id));
        assert_eq!(fresh.prune_within(None, &HashSet::new(), 0), 1);
    }

    #[test]
    fn a_copy_whose_transfer_is_still_running_survives_any_prune() {
        // Taken, not yet in the journal, older than both the eviction age and
        // the orphan grace: a slow overwrite. Pruned, it took the undo with it.
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let a = file(&dir, "a", &[b'x'; 100]);
        let running = s.keep(&a).id().unwrap();
        age(&s, &running, 48 * HOUR);
        assert_eq!(s.prune_within(Some(&HashSet::new()), &HashSet::new(), 0), 0);
        assert!(s.has(&running));

        // A daemon that did not take it (a restart) treats it as an orphan.
        let fresh = store(&dir);
        assert_eq!(
            fresh.prune_within(Some(&HashSet::new()), &HashSet::new(), 0),
            1
        );
    }

    #[test]
    fn pruning_an_empty_store_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        assert_eq!(s.prune(Some(&HashSet::new()), &HashSet::new()), 0);
        assert_eq!(s.size(), 0);
    }

    #[test]
    fn the_store_reports_what_it_is_costing() {
        // A UI should be able to say how much disk this is using, or the
        // feature becomes something that quietly grows.
        let dir = tempfile::tempdir().unwrap();
        let s = store(&dir);
        let a = file(&dir, "a", b"0123456789");
        s.keep(&a);
        s.keep(&a);
        assert_eq!(s.size(), 20);
    }
}
