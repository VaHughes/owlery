// SPDX-License-Identifier: GPL-3.0-or-later
//! What a `.filepart` is a part *of*, for the SFTP and FTP arms.
//!
//! **Why a part file is not enough on its own.** Those arms used to treat the
//! staging file's length as the whole ledger: a retry continued from however
//! long the part was. Two things that are not a resume pass that test:
//!
//! - **A part longer than the source.** Cancel a 10 MB download at 6 MB, then
//!   download a 2 MB file to the same name. The old code clamped the offset to
//!   the new file's size, read nothing, counted 2 MB, and renamed the 6 MB
//!   prefix of the *other* file into place as a verified, finished download.
//! - **A part of an earlier version.** Pause an upload, edit the file, resume.
//!   The result was the old prefix and the new tail, the right size, committed.
//!   As a move, the source was then deleted.
//!
//! So a transfer that starts from zero first records **what it is copying**
//! (a fingerprint of the source: its identity, size and time) under a key
//! naming the part file. A retry continues only when the record is there and
//! the source still matches it. Otherwise it truncates and starts again. A part
//! with no record, such as one left by an older build, starts again too: that
//! costs one resume, once, and a resume nobody can vouch for is how the two
//! cases above happened.
//!
//! The WebDAV arm keeps its own records with an offset in them
//! (`http_store/dav_resume.rs`), because there the server's length is not
//! trustworthy after a cut-off ranged PUT. Here it is, so the part file stays
//! the record of *how much*, and this one only says *of what*.
//!
//! Records live in `$XDG_STATE_HOME/owlery/resume`, one file per key, named by
//! the key's hash, written privately and replaced atomically. Nothing is
//! written beside the user's file or on the server.

use sha2::{Digest, Sha256};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::time::Duration;

/// A guarded download accesses its private directory through an open fd so a
/// renamed or replaced directory cannot redirect writes. The fd number is
/// process-local. Use the underlying directory name for the durable ledger.
pub(crate) fn download_key(part: &std::path::Path) -> String {
    let real = part.parent().and_then(|dir| {
        let fd = dir.strip_prefix("/proc/self/fd").ok()?.to_str()?;
        fd.parse::<u32>().ok()?;
        Some(std::fs::read_link(dir).ok()?.join(part.file_name()?))
    });
    format!("download {}", real.as_deref().unwrap_or(part).display())
}

/// Records nobody came back for are removed after this long.
const STALE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Where the records live. `None` when there is no state directory at all, in
/// which case nothing is remembered and every transfer starts from zero.
#[derive(Debug, Clone)]
pub struct Ledger {
    dir: Option<PathBuf>,
}

impl Ledger {
    /// `$XDG_STATE_HOME/owlery/resume`.
    #[must_use]
    pub fn default_dir() -> Self {
        let dir = directories::ProjectDirs::from("io", "owlery", "owlery")
            .map(|d| d.state_dir().unwrap_or_else(|| d.data_dir()).join("resume"));
        Self { dir }
    }

    /// Records in `dir` instead, for tests.
    #[must_use]
    pub fn at(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    fn file(&self, key: &str) -> Option<PathBuf> {
        let digest = Sha256::digest(key.as_bytes());
        let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Some(self.dir.as_ref()?.join(format!("{name}.part")))
    }

    /// Whether the part under `key` was started from a source with exactly
    /// this fingerprint.
    pub async fn vouches_for(&self, key: &str, fingerprint: &str) -> bool {
        let Some(file) = self.file(key) else {
            return false;
        };
        tokio::fs::read_to_string(file)
            .await
            .is_ok_and(|text| text == record(key, fingerprint))
    }

    /// Record that the part under `key` is now being written from a source
    /// with this fingerprint. Called before the first byte of a fresh start.
    ///
    /// A failure is logged and otherwise ignored: the transfer still runs, and
    /// a retry, finding no record, starts from zero, which is slow and true.
    pub async fn begin(&self, key: &str, fingerprint: &str) {
        let Some(file) = self.file(key) else { return };
        if let Err(e) = write_private(&file, &record(key, fingerprint)).await {
            tracing::warn!("could not record what a partial transfer is of: {e}");
            // A stale record from an earlier source must not survive a failed
            // write and vouch for this one's part.
            let _ = tokio::fs::remove_file(&file).await;
        }
    }

    /// The part under `key` is gone: committed, or thrown away.
    pub async fn finish(&self, key: &str) {
        if let Some(file) = self.file(key) {
            let _ = tokio::fs::remove_file(file).await;
        }
    }

    /// Remove records older than [`STALE`].
    pub async fn prune(&self) {
        let Some(dir) = &self.dir else { return };
        let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let old = entry
                .metadata()
                .await
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > STALE);
            let ours = entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.ends_with(".part") || n.ends_with(".part.tmp"));
            if old && ours {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
}

/// The key goes into the record too, so a hash collision (or a record copied
/// between names) can never vouch for a different part.
fn record(key: &str, fingerprint: &str) -> String {
    format!("owlery-resume 1\n{key}\n{fingerprint}\n")
}

async fn write_private(file: &std::path::Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut tmp = file.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let body = text.to_owned();
    let tmp2 = tmp.clone();
    tokio::task::spawn_blocking(move || {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp2)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()
    })
    .await
    .map_err(std::io::Error::other)??;
    tokio::fs::rename(&tmp, file).await
}

/// The fingerprint of a local file: which file it is and what state it is in.
/// Device and inode, so a different file renamed into its place does not match,
/// and change time as well as modification time, because a program
/// saving over the file can preserve its timestamp and length.
#[must_use]
pub fn local_fingerprint(m: &std::fs::Metadata) -> String {
    // The daemon passes a pinned /proc/self/fd path. Its descriptor
    // number can change across retries, the inode identity cannot.
    use std::os::unix::fs::MetadataExt as _;
    format!(
        "local dev={} ino={} size={} mtime={}.{} ctime={}.{}",
        m.dev(),
        m.ino(),
        m.size(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec()
    )
}

/// The fingerprint of a remote file: where it is, how long, and when it was
/// last changed, as the server reports it. `None` for the time when the server
/// does not say, which then has to match `None` again. Weaker, and said so: a
/// same-size edit on such a server is not seen.
#[must_use]
pub fn remote_fingerprint(host: &str, path: &str, size: u64, mtime: Option<u64>) -> String {
    let mtime = mtime.map_or_else(|| "unknown".to_owned(), |t| t.to_string());
    format!("remote {host} {path} size={size} mtime={mtime}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_same_size_save_with_the_same_timestamp_invalidates_a_partial_upload() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("original");
        std::fs::write(&local, "before").unwrap();
        let before = local.metadata().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&local, "edited").unwrap();
        std::fs::File::open(&local)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        let after = local.metadata().unwrap();
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_ne!(local_fingerprint(&before), local_fingerprint(&after));
    }

    #[tokio::test]
    async fn a_record_vouches_only_for_the_source_it_named() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::at(dir.path().join("resume"));
        assert!(!ledger.vouches_for("k", "a").await, "no record, no resume");
        ledger.begin("k", "a").await;
        assert!(ledger.vouches_for("k", "a").await);
        assert!(!ledger.vouches_for("k", "b").await, "a different source");
        assert!(!ledger.vouches_for("other", "a").await, "a different part");
        ledger.begin("k", "b").await;
        assert!(!ledger.vouches_for("k", "a").await, "replaced, not added");
        ledger.finish("k").await;
        assert!(!ledger.vouches_for("k", "b").await, "and gone after");
    }

    #[tokio::test]
    async fn records_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::at(dir.path().join("resume"));
        ledger.begin("k", "a").await;
        let file = ledger.file("k").unwrap();
        let mode = std::fs::metadata(file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn no_state_directory_means_nothing_is_vouched_for() {
        let ledger = Ledger { dir: None };
        ledger.begin("k", "a").await;
        assert!(!ledger.vouches_for("k", "a").await);
    }
}
