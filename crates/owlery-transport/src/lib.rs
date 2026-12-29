// SPDX-License-Identifier: GPL-3.0-or-later

//! Owlery transport layer — how the app reaches a remote filesystem.
//!
//! An early prototype of both approaches
//! settled the native-SSH-vs-system-`ssh` question in favour of spawning the
//! system `ssh` ("arm A"): `ssh(1)` resolves ssh_config — HostName, Port, User,
//! IdentityFile, ProxyJump — and owns the host-key policy, so Owlery never
//! parses ssh_config, never implements SSH crypto, and never maintains a second
//! host database. That is the product's trust story, not an implementation
//! shortcut.
//!
//! The choice stays reversible by keeping every arm behind [`Transport`]. A
//! pure-Rust arm (russh) was prototyped and can be revived for a
//! sandbox-native future; it is deliberately not shipped here because its
//! host-key policy would be ours to get right, silently.
//!
//! There is a second shipped arm, [`Ftp`] — FTP and FTPS, the
//! legacy checkbox. It is behind the same trait and it is *not* the same trade:
//! it links a TLS stack, because unlike SSH there is no system client to spawn.
//! The whole argument, and what it costs a crate whose selling point is owning
//! no crypto, is in that module's documentation.

mod error;
mod ftp;
mod http_address;
mod http_store;
pub use http_address::{S3Address, S3Provider, WebDavAddress};
pub use http_store::{S3Limits, WebDav, S3};
pub mod known_hosts;
mod staging;
mod system_ssh;
mod verify;

pub mod address;
pub mod agent;
pub mod askpass;
pub mod hostkey;
pub mod hosts;
pub mod resume;
pub mod ssh_config;

pub use address::{AddressError, Destination, FtpAddress};
pub use error::{describe, plain, Reason, TransportError};
pub use ftp::{
    Ftp, FtpTarget, PlaintextChoice, PlaintextWarning, Protection, DEFAULT_PORT as FTP_DEFAULT_PORT,
};
pub use system_ssh::SystemSsh;
pub use verify::{ReadCheck, RemoteVersion};

use std::cmp::Ordering;
use std::ops::ControlFlow;
use std::path::Path;
use std::path::PathBuf;

/// Where to connect, for the system-ssh arm. Deliberately thin — a host alias
/// plus an optional config file — because the whole point of that arm is that
/// `ssh(1)` resolves everything else from ssh_config. Growing fields here
/// (port, user, key path) would mean we started re-resolving what ssh already
/// resolves; treat that as a design smell, not a feature.
///
/// The FTP arm has its own [`FtpTarget`] rather than sharing this one, because
/// there is no ssh_config and no resolver to defer to: every fact this type
/// deliberately does not carry is one that arm has to. One struct for both
/// would mean half its fields were dead weight in each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// A host alias exactly as the user would type it after `ssh`.
    pub host: String,
    /// Config file passed as `-F`. `None` means the user's real
    /// `~/.ssh/config`, which is the normal production case; tests point this
    /// at a rig-local config so they never touch the user's SSH world.
    pub config_file: Option<PathBuf>,
}

/// One row of a directory listing. `mode` is the raw permission bits
/// (`0o644`-style) rather than a formatted string, because presentation belongs
/// to the UI and the daemon needs the bits for chmod round-trips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub len: u64,
    pub is_dir: bool,
    /// `None` when the server did not send permissions — SFTP makes most
    /// attributes optional, so absence is a fact to display, not an error.
    pub mode: Option<u32>,
    /// Seconds since the Unix epoch, when the server sent a modification time.
    ///
    /// **Reading a time and showing a column are two different decisions, and
    /// only the second one was ever made.** `browse_view` draws no MODIFIED
    /// column because a column blank on half the servers reads as "this file
    /// has no date" rather than "we did not look" — that is a statement about a
    /// column, and it never said the time was not worth *asking* for. Directory
    /// comparison has to say which side is newer, and the alternative to
    /// keeping this field is a second `stat` per file per pane at comparison
    /// time: a round trip each for something the listing already carried and we
    /// threw away.
    ///
    /// `None` is neither an error nor a zero. SFTP's attributes are optional
    /// throughout, so a server may answer a listing with a size and nothing
    /// else, and anything downstream must be able to say "we were not told"
    /// instead of folding that into "unchanged" — see `owlery_gtk::compare`,
    /// where the two are separate verdicts on purpose.
    ///
    /// Whole seconds rather than a `SystemTime`, because SFTP v3 carries mtime
    /// as a `u32` of seconds and a local nanosecond reading has a precision the
    /// remote side can never match. Truncating at each source keeps the two
    /// panes' numbers comparable, instead of leaving every comparison to
    /// rediscover that one side measures finer than the other. `i64`, not
    /// `u32`, because a local file can legitimately predate 1970.
    pub modified: Option<i64>,
}

impl Entry {
    /// Transfers operate on regular files and folders. A missing POSIX
    /// type is common on FTP and HTTP, not evidence of a special file.
    #[must_use]
    pub fn is_link_or_special(&self) -> bool {
        self.mode.is_some_and(|mode| {
            let kind = mode & 0o170000;
            kind != 0 && kind != if self.is_dir { 0o040000 } else { 0o100000 }
        })
    }
}

/// A connected session to one remote host.
///
/// `#[async_trait]` rather than async-fn-in-trait, on purpose: the
/// daemon holds `Box<dyn Transport>` and picks an arm at runtime, and
/// async-fn-in-trait is not dyn-compatible. The prototype hit exactly this
/// — the boxed-future overhead per call is noise
/// next to a network round-trip.
///
/// Connecting is *not* on the trait: a constructor returning `Self` can never
/// be called through `dyn`, so each arm exposes an inherent `connect` (e.g.
/// [`SystemSsh::connect`]) and the daemon boxes the result. That keeps the
/// trait exactly the surface that dynamic dispatch can actually use.
#[async_trait::async_trait]
pub trait Transport: Send {
    /// Which arm this is, for logs and diagnostics — never for behaviour
    /// switches, which would defeat the point of the trait.
    fn describe(&self) -> &'static str;

    /// Whether the session is still safe for another job after a stop.
    /// A stream protocol can have leftover replies after cancellation.
    fn reusable(&self) -> bool {
        true
    }

    /// List `path`, dot-entries removed, sorted by [`listing_order`].
    async fn list_dir(&mut self, path: &str) -> Result<Vec<Entry>, TransportError>;

    /// List several independent directories in input order. Implementations
    /// may multiplex bounded requests; each failed directory remains an error.
    async fn list_dirs(&mut self, paths: &[String]) -> Vec<Result<Vec<Entry>, TransportError>> {
        let mut results = Vec::with_capacity(paths.len());
        for path in paths {
            results.push(self.list_dir(path).await);
        }
        results
    }

    /// Create `path` on the server, and its parents, doing nothing if it is
    /// already there.
    ///
    /// Needed because a recursive upload has to put the directories somewhere
    /// before the files can land in them, and SFTP has no "create parents"
    /// operation — the client walks down making each level. Succeeding on a
    /// directory that already exists is the useful contract here: a transfer of
    /// three files into one new folder must not fail on the second.
    async fn create_dir(&mut self, path: &str) -> Result<(), TransportError>;

    /// Delete one file.
    ///
    /// Separate from [`Transport::remove_dir`] rather than one `remove` that
    /// works out which it is: SFTP has two operations (`SSH_FXP_REMOVE` and
    /// `SSH_FXP_RMDIR`) and they mean different things, so a caller that has
    /// already decided it is deleting a file says so. The version that guesses
    /// is the one that removes a directory because a listing raced it.
    ///
    /// There is deliberately **no recursive delete on the trait.** A directory
    /// is expanded into its contents by the caller, for the same reason a
    /// directory is never a single queue job: one operation per file is what
    /// makes progress, cancellation and — here especially — *keeping what was
    /// deleted* work per item. A single recursive call would be a black box
    /// that either succeeds or leaves an unknown amount gone.
    async fn remove_file(&mut self, path: &str) -> Result<(), TransportError>;

    /// HTTP implementations must also condition the DELETE itself. FTP
    /// and SFTP can check the name only just before sending the command.
    async fn remove_if_unchanged(
        &mut self,
        path: &str,
        expected: &RemoteVersion,
    ) -> Result<(), TransportError> {
        self.recheck_file(path, expected).await?;
        self.remove_file(path).await
    }

    /// Remove one *empty* directory.
    ///
    /// Empty is not a limitation we could lift cheaply: `SSH_FXP_RMDIR` refuses
    /// a directory with anything in it, and that refusal is a safety net worth
    /// keeping. A caller deletes the contents first, deepest first, and the
    /// failure it gets if it got that wrong is "the directory is not empty"
    /// rather than a tree that is silently gone.
    async fn remove_dir(&mut self, path: &str) -> Result<(), TransportError>;

    /// Rename `from` to `to`, refusing if `to` already exists.
    ///
    /// The refusal is the point, and it costs a `stat` before the rename.
    /// SFTP's rename replaces the destination — `openssh-sftp-client` uses the
    /// `posix-rename` extension where a server offers it, which is atomic
    /// *replace* — so the natural implementation of "rename this file" quietly
    /// destroys whatever was already called that. Returns
    /// [`TransportError::Exists`] instead, typed so a caller can ask the user
    /// rather than print an error.
    ///
    /// The check is not atomic with the rename and cannot be: SFTP has no
    /// "rename if absent". Between the two, someone else could create the
    /// destination. That race is worth losing — it needs a second writer on the
    /// same path in the same instant, and the alternative is losing the file
    /// every time rather than almost never.
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), TransportError>;

    /// How many bytes `remote` is, according to the server.
    ///
    /// Separate from [`Transport::download`], which learns the same number
    /// internally, because a caller needs it *before* the transfer to say
    /// anything useful about progress — a queue that only discovers a file's
    /// size once it has finished copying it can never draw a progress bar, only
    /// a running byte count. The extra round trip is one `stat` against several
    /// seconds of transfer.
    async fn size_of(&mut self, remote: &str) -> Result<u64, TransportError>;

    /// A regular file, including whatever identifying information is
    /// available beyond its size. Never a directory or a known link.
    async fn file_version(&mut self, remote: &str) -> Result<RemoteVersion, TransportError>;

    async fn recheck_file(
        &mut self,
        remote: &str,
        expected: &RemoteVersion,
    ) -> Result<(), TransportError> {
        if self.file_version(remote).await? == *expected {
            Ok(())
        } else {
            Err(TransportError::Changed {
                path: remote.into(),
            })
        }
    }

    /// A failed size query is not proof that a destination is free. Used
    /// before destructive operations that may need to keep a previous version.
    async fn size_if_present(&mut self, remote: &str) -> Result<Option<u64>, TransportError> {
        match self.size_of(remote).await {
            Ok(size) => Ok(Some(size)),
            Err(e) if e.reason() == Reason::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Some object stores implement a rename by relaying file bytes. The
    /// callback reports physical bytes across both legs, separate from file size.
    async fn rename_with_progress(
        &mut self,
        from: &str,
        to: &str,
        progress: &mut Progress<'_>,
    ) -> Result<(), TransportError> {
        if progress(0).is_break() {
            return Err(TransportError::Interrupted {
                path: from.into(),
                bytes_done: 0,
            });
        }
        self.rename(from, to).await
    }

    /// Ask the *server* what `path` resolves to, absolutely.
    ///
    /// On the trait rather than computed client-side because only the server
    /// knows: `.` is wherever it dropped the session (the user's home, for
    /// OpenSSH's sftp-server, but that is the server's policy and not ours to
    /// assume), and symlinks resolve on its side. A pane header that showed a
    /// path we guessed would be a small lie in the one place a user checks
    /// before typing `rm`.
    ///
    /// **This does not prove the path exists.** `SSH_FXP_REALPATH` resolves a
    /// name; OpenSSH answers with the canonical spelling whether or not
    /// anything is there. Use [`Transport::list_dir`] to find out. Pinned by
    /// `tests/rig.rs`, because the opposite reading is the natural one.
    async fn realpath(&mut self, path: &str) -> Result<String, TransportError>;

    /// One fresh read from byte zero without staging or resuming. Only
    /// an exact length and a stable path through EOF return a version.
    /// Discard any observed bytes if this returns None or fails.
    async fn read_checked(
        &mut self,
        remote: &str,
        check: ReadCheck<'_>,
        length: u64,
        progress: &mut Progress<'_>,
    ) -> Result<Option<RemoteVersion>, TransportError>;

    /// Compare against a pinned local file without another copy on disk.
    async fn matches_file(
        &mut self,
        remote: &str,
        local: std::fs::File,
        length: u64,
        progress: &mut Progress<'_>,
    ) -> Result<Option<RemoteVersion>, TransportError> {
        let check = ReadCheck::Compare(tokio::fs::File::from_std(local));
        self.read_checked(remote, check, length, progress).await
    }

    /// Fetch `remote` to `local`, resuming if a previous attempt left part of it.
    ///
    /// Writes to `<local>.filepart` and only renames into place once the byte
    /// count matches the source. A caller that sees `Ok` can rely on the file at
    /// `local` being complete.
    async fn download(
        &mut self,
        remote: &str,
        local: &Path,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError>;

    /// Send `local` to `remote`, resuming if a previous attempt left part of it.
    ///
    /// Same staging rule in the other direction, which matters more here: the
    /// destination is someone's server, and a half-written file that looks
    /// finished is how deploys break.
    async fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError>;

    /// Separate logical upload progress from physical bytes relayed to commit
    /// an object store stage. Ordinary filesystem transports need no relay.
    async fn upload_with_commit_progress(
        &mut self,
        local: &Path,
        remote: &str,
        progress: &mut Progress<'_>,
        relay: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        if relay(0).is_break() {
            return Err(TransportError::Interrupted {
                path: remote.into(),
                bytes_done: 0,
            });
        }
        self.upload(local, remote, progress).await
    }

    /// Refuse before sending bytes when the negotiated server extensions
    /// already rule out the requested final operation. The commit itself
    /// still enforces the same preconditions.
    fn check_upload(&self, _replace: bool) -> Result<(), &'static str> {
        Ok(())
    }

    /// Commit an already uploaded private staging file. `replace = false`
    /// requires an atomic no-clobber operation, not a preceding existence
    /// check. Unsupported servers must refuse without touching the target.
    async fn commit_upload(
        &mut self,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<(), TransportError> {
        Err(TransportError::Rename {
            from: from.into(),
            to: to.into(),
            source: format!("guarded upload commit is unavailable (replace={replace})").into(),
        })
    }

    /// No previous version means the name must still be free. Where
    /// available the server enforces this condition on the write itself.
    async fn commit_upload_with_progress(
        &mut self,
        from: &str,
        to: &str,
        previous: Option<&RemoteVersion>,
        progress: &mut Progress<'_>,
    ) -> Result<(), TransportError> {
        if progress(0).is_break() {
            return Err(TransportError::Interrupted {
                path: to.into(),
                bytes_done: 0,
            });
        }
        if let Some(expected) = previous {
            self.recheck_file(to, expected).await?;
        }
        self.commit_upload(from, to, previous.is_some()).await
    }

    /// Throw away what an abandoned upload to the staging name `staged` left
    /// that a listing cannot show. On a filesystem the `.filepart` is a file
    /// the user can see and delete, so there is nothing to do. On S3 a
    /// multipart upload's parts are invisible, billed, and kept until
    /// someone aborts them — so a job removed from the queue must.
    async fn discard_partial_upload(&mut self, staged: &str) -> Result<(), TransportError> {
        let _ = staged;
        Ok(())
    }

    /// Graceful shutdown. Consumes the session (`Box<Self>` so it stays
    /// callable through `dyn`): the underlying SFTP client flushes and joins
    /// its tasks on close, and a session must not be reusable afterwards.
    async fn close(self: Box<Self>) -> Result<(), TransportError>;
}

/// Directories first, then names — the order every pane in the app shows, so it
/// lives here once instead of being re-derived (differently) per view.
/// What a finished transfer moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transferred {
    /// Size of the completed file.
    pub total: u64,
    /// Byte offset the transfer started from. Non-zero means it resumed a
    /// previous attempt rather than starting again — worth showing the user,
    /// because it is the difference between a retry costing seconds and
    /// costing an hour.
    pub resumed_from: u64,
}

/// Called as bytes move, with the running total for this file.
///
/// Returning [`ControlFlow::Break`] stops the transfer at the next chunk
/// boundary and yields [`TransportError::Interrupted`]. The `.filepart` is left
/// in place, so what looks like a cancellation from here is a resume point from
/// the next attempt's side — which is what lets the queue pause a job that is
/// half-way through a large file instead of only between jobs.
///
/// A trait object rather than a generic parameter because [`Transport`] has to
/// stay dyn-compatible; a generic method would make it un-boxable, which is the
/// exact problem the trait was reshaped to avoid.
pub type Progress<'a> = dyn FnMut(u64) -> ControlFlow<()> + Send + 'a;

pub fn listing_order(a: &Entry, b: &Entry) -> Ordering {
    b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name))
}

/// Taken by every test that changes this process's environment, and by
/// every test that reads a variable one of those changes. Restores what it
/// changed when dropped, so no test sees another's leftovers.
#[cfg(test)]
pub(crate) struct TestEnv {
    _guard: std::sync::MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

#[cfg(test)]
impl TestEnv {
    pub(crate) fn lock() -> Self {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        Self {
            _guard: LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            saved: Vec::new(),
        }
    }

    /// Remember `key`'s value, to be put back on drop.
    pub(crate) fn save(&mut self, key: &'static str) {
        self.saved.push((key, std::env::var_os(key)));
    }
}

#[cfg(test)]
impl Drop for TestEnv {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..).rev() {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// Whether a name a server listed can be one entry in a local folder.
///
/// Every arm's listing passes through this. A name with `/` in it, or `..`,
/// was joined onto a local path by a folder download, and a hostile server
/// could write outside the folder that was asked for (2026-12-09). These
/// names cannot exist on a local disk, so leaving them out can never make a
/// mirror delete anything there.
#[must_use]
pub fn is_entry_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool) -> Entry {
        Entry {
            name: name.into(),
            len: 0,
            is_dir,
            mode: None,
            modified: None,
        }
    }

    #[test]
    fn listing_order_puts_directories_before_files() {
        assert_eq!(
            listing_order(&entry("zzz", true), &entry("aaa", false)),
            Ordering::Less
        );
        assert_eq!(
            listing_order(&entry("aaa", false), &entry("zzz", true)),
            Ordering::Greater
        );
    }

    #[test]
    fn listing_order_breaks_ties_by_name() {
        assert_eq!(
            listing_order(&entry("a", false), &entry("b", false)),
            Ordering::Less
        );
        assert_eq!(
            listing_order(&entry("b", true), &entry("a", true)),
            Ordering::Greater
        );
        assert_eq!(
            listing_order(&entry("same", false), &entry("same", false)),
            Ordering::Equal
        );
    }

    #[test]
    fn listing_order_sorts_a_mixed_listing() {
        let mut v = [
            entry("app.js", false),
            entry("uploads", true),
            entry(".env", false),
            entry("assets", true),
        ];
        v.sort_by(listing_order);
        let names: Vec<&str> = v.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["assets", "uploads", ".env", "app.js"]);
    }

    #[test]
    fn a_listed_name_must_be_one_local_entry() {
        assert!(is_entry_name("report.pdf"));
        assert!(is_entry_name(".hidden"));
        assert!(
            is_entry_name("a\\b"),
            "a backslash is an ordinary byte here"
        );
        for bad in ["", ".", "..", "a/b", "../x", "/etc", "a\0b"] {
            assert!(!is_entry_name(bad), "{bad:?}");
        }
    }

    // Compile-time proof of the crate's one non-negotiable requirement: the
    // daemon must be able to hold `Box<dyn Transport>`. If a trait change
    // breaks dyn-compatibility, this fails to build rather than surfacing at
    // the point of writing the daemon.
    #[test]
    fn transport_is_dyn_compatible() {
        fn assert_dyn(_: Option<Box<dyn Transport>>) {}
        assert_dyn(None);
    }
}
