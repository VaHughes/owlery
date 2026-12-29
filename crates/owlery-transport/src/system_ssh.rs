// SPDX-License-Identifier: GPL-3.0-or-later

//! Arm A: spawn the system `ssh`, speak SFTP over its stdin/stdout.
//!
//! We run `ssh -s <host> sftp` ourselves and hand the child's pipes to
//! [`Sftp::new`]. The first prototype used the `openssh` crate's control-master session
//! instead, which was the shorter road at the time and has been abandoned for a
//! specific reason: it passes `BatchMode=yes` and `stdin(null)` unconditionally
//! and exposes no way to change either, so **a host that authenticates with a
//! password cannot be connected to at all**. Owlery treats that user
//! — the one whose host emailed them a password — as a target, so a dependency
//! quietly ruling them out is not a trade we can make.
//!
//! Owning the invocation also removed two entries from the gotcha list rather
//! than working around them: there is no ControlMaster socket, so the ~104-byte
//! Unix socket path limit cannot be hit, and there is no `openssh::Session` to
//! close, so the upstream panic on closing a dead one cannot fire.
//!
//! What we give up is ssh's connection multiplexing. Nothing used it: the daemon
//! already holds one session per host across consecutive jobs, which is the same
//! saving by a different route.

use crate::{
    listing_order, Entry, Progress, RemoteVersion, Target, Transferred, Transport, TransportError,
};
use futures::StreamExt;
use openssh_sftp_client::file::TokioCompatFile;
use openssh_sftp_client::{Sftp, SftpOptions};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};

/// Suffix for in-progress transfers.
///
/// The destination never holds a partial file under its real name: bytes land in
/// `<name>.filepart` and the rename only happens once the size is verified. A
/// crash therefore leaves an obviously-unfinished file that the next attempt
/// resumes, rather than something that looks complete and is not.
const PART_SUFFIX: &str = ".filepart";

/// How long a connection gets before we give up on it.
///
/// Generous, because a `ProxyJump` chain over a slow link is a legitimate
/// minute — but not unbounded, because the alternative to a timeout here is a
/// window that never comes back. `ConnectTimeout` below covers only the TCP
/// handshake; this covers everything after it, including authentication.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How much of ssh's stderr is kept: the end, which is where the reason is.
const STDERR_KEPT: usize = 16 * 1024;

/// How long a close may take before ssh is killed instead.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long to wait for ssh's last words after it has exited.
const DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// How much to move per round trip. Large enough that the SFTP window stays fed,
/// small enough that progress updates stay responsive on a slow link.
const CHUNK: usize = 64 * 1024;

fn part_path_local(local: &Path) -> std::path::PathBuf {
    let mut name = local.as_os_str().to_owned();
    name.push(PART_SUFFIX);
    std::path::PathBuf::from(name)
}

/// A live session over the system `ssh`. One value per remote host; get one
/// with [`SystemSsh::connect`], use it through [`Transport`], and hand it back
/// with [`Transport::close`].
pub struct SystemSsh {
    sftp: Sftp,
    /// The `ssh` process. Held so it can be waited on — an sftp session whose
    /// child is left running is an `ssh` per connection accumulating for the life
    /// of the daemon.
    child: tokio::process::Child,
    /// Everything ssh wrote to stderr, drained continuously.
    ///
    /// Continuously because a full pipe blocks the writer: ssh printing more
    /// diagnostics than a pipe buffer holds would hang mid-connect, which is the
    /// worst possible way to fail. It is also where the *reason* lives — SFTP
    /// itself only reports that the subsystem did not start.
    stderr: Arc<Mutex<String>>,
    /// The host as the caller named it, for [`crate::resume::remote_fingerprint`].
    host: String,
    /// What each `.filepart` is a part of (`resume.rs`).
    ledger: crate::resume::Ledger,
}

/// Refuse an ssh host that ssh would not read as a host.
///
/// A host string reaches `ssh` verbatim (`address.rs`), and bookmarks,
/// workspaces and automations are files anyone can hand somebody. One that
/// began with `-` — `-oProxyCommand=…` — was read by ssh as an option and ran
/// its command on connect (2026-12-09). Every spawn also passes `--` before
/// the host; this is the sentence the user sees instead of ssh's.
pub fn check_host(host: &str) -> Result<(), TransportError> {
    validate_host(host).map_err(|why| TransportError::Connect {
        host: host.to_owned(),
        source: why.into(),
    })
}

pub(crate) fn validate_host(host: &str) -> Result<(), &'static str> {
    let why = if host.is_empty() {
        "no host was given"
    } else if host.starts_with('-') {
        "a host cannot begin with '-'"
    } else if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        "a host cannot contain spaces or control characters"
    } else if host
        .rsplit_once('@')
        .is_some_and(|(user, _)| user.contains(':'))
    {
        "use user@host without a password. Owlery asks for it separately"
    } else {
        return Ok(());
    };
    Err(why)
}

// Manual because `Sftp` is not `Debug`; there is nothing useful to print from a
// live protocol handle anyway, but callers (and `Result::expect_err` in tests)
// reasonably expect the session type itself to be debuggable.

impl std::fmt::Debug for SystemSsh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemSsh").finish_non_exhaustive()
    }
}

impl SystemSsh {
    // An existing stage can be a link into another file. Even a dangling
    // link must block creation. Only a genuine ENOENT means "start fresh".
    async fn staged_size(&self, part: &str) -> Result<Option<u64>, TransportError> {
        Ok(self.regular_version(part).await?.map(|v| v.length()))
    }

    async fn regular_version(&self, part: &str) -> Result<Option<RemoteVersion>, TransportError> {
        use openssh_sftp_client::{error::SftpErrorKind, Error};
        match self.sftp.fs().symlink_metadata(part).await {
            Ok(m) if m.file_type().is_some_and(|kind| kind.is_file()) => {
                let modified = m.modified().map(|t| i64::from(t.into_raw()));
                m.len()
                    .map(|len| Some(RemoteVersion::attributes(len, modified, None)))
                    .ok_or_else(|| TransportError::Transfer {
                        path: part.to_owned(),
                        source: "the server did not report the file's size".into(),
                    })
            }
            Ok(_) => Err(TransportError::Exists {
                path: part.to_owned(),
            }),
            Err(Error::SftpError(SftpErrorKind::NoSuchFile, _)) => Ok(None),
            Err(source) => Err(TransportError::Transfer {
                path: part.to_owned(),
                source: source.into(),
            }),
        }
    }

    async fn list_one(&self, path: &str) -> Result<Vec<Entry>, TransportError> {
        let err = |source: openssh_sftp_client::Error| TransportError::ListDir {
            path: path.to_owned(),
            source: source.into(),
        };

        let mut fs = self.sftp.fs();
        let dir = fs.open_dir(path).await.map_err(err)?;
        let mut entries = Vec::new();
        // ReadDir is !Unpin (self-referential), so it has to be pinned before
        // it can be polled as a stream. Spike gotcha; costs an afternoon if
        // rediscovered.
        let mut read_dir = Box::pin(dir.read_dir());
        while let Some(item) = read_dir.next().await {
            let item = item.map_err(err)?;
            let name = item
                .filename()
                .to_str()
                .ok_or_else(|| TransportError::NonUtf8 { path: path.into() })?
                .to_owned();
            // "." and ".." are the server's business, not a pane row. Other
            // dotfiles stay in — hiding them is a UI toggle, not a transport
            // policy.
            if name == "." || name == ".." {
                continue;
            }
            if !crate::is_entry_name(&name) {
                tracing::warn!(
                    ?name,
                    path,
                    "left out a listed name that cannot be a file here"
                );
                continue;
            }
            let meta = item.metadata();
            entries.push(Entry {
                name,
                len: meta.len().unwrap_or(0),
                is_dir: meta.file_type().map(|t| t.is_dir()).unwrap_or(false),
                // The library splits POSIX st_mode in two. Restore the type
                // bits as well: otherwise a link looks like an ordinary file
                // to every client checking a copy or a deletion.
                mode: meta.permissions().map(|p| {
                    p.as_raw().bits() | meta.file_type().map_or(0, |kind| kind.as_raw() as u32)
                }),
                // `modified()` is `None` unless the server set the mtime flag
                // on this entry's attributes, which is the honest answer and
                // not a reason to fall back to the epoch: a listing that
                // reported every undated file as 1970 would make a comparison
                // confidently declare the wrong side older. The protocol's
                // `u32` of seconds widens to `i64` without loss, and it is the
                // reason `Entry::modified` is seconds rather than a richer
                // clock — this is all the precision the wire has.
                modified: meta.modified().map(|t| i64::from(t.into_raw())),
            });
        }
        entries.sort_by(listing_order);
        Ok(entries)
    }

    /// Connect to `target` by spawning `ssh`.
    ///
    /// Inherent rather than a trait method: constructors cannot be called
    /// through `dyn Transport` (see the trait's docs), so each arm names its
    /// own way in and the caller boxes the result.
    pub async fn connect(target: &Target) -> Result<Self, TransportError> {
        Self::connect_inner(target, None).await
    }

    /// Associate authentication prompts with the queue job waiting for them.
    pub async fn connect_for_job(target: &Target, job_id: u64) -> Result<Self, TransportError> {
        Self::connect_inner(target, Some(job_id)).await
    }

    async fn connect_inner(target: &Target, job_id: Option<u64>) -> Result<Self, TransportError> {
        check_host(&target.host)?;
        let mut cmd = tokio::process::Command::new("ssh");
        if let Some(id) = job_id {
            cmd.env("OWLERY_JOB_ID", id.to_string());
        } else {
            cmd.env_remove("OWLERY_JOB_ID");
        }
        crate::ssh_config::apply(&mut cmd, target.config_file.as_deref());
        cmd
            // Strict, overriding whatever the config says: a host-key failure
            // must be a hard error, never a silent accept, because the UI turns
            // it into the host-key alarm. First-connect recording is a
            // UI-mediated flow, not something the transport does behind the
            // user's back.
            .arg("-o")
            .arg("StrictHostKeyChecking=yes")
            .arg("-o")
            .arg("ConnectTimeout=15")
            // No terminal, and never try to allocate one: this is a pipe, and a
            // pty here would put ssh into interactive mode with nobody at the
            // keyboard.
            .arg("-T")
            // `-s` makes the final argument a subsystem name rather than a
            // command, which is how sftp is reached without depending on a
            // `sftp-server` binary being on the remote PATH.
            .arg("-s")
            // The host is never an option, whatever a bookmark, workspace or
            // automation file says (`check_host`).
            .arg("--")
            .arg(&target.host)
            .arg("sftp")
            // Which host this is about, for whoever answers the prompt. The
            // rest of the askpass wiring is process-wide environment set at
            // startup; only the tag varies per connection.
            .env(crate::askpass::TAG_VAR, &target.host)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Kill the ssh child if this handle is ever dropped without a
            // close. A leaked ssh per failed connection is a slow leak that
            // only shows up on a long-running daemon.
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| TransportError::Connect {
            host: target.host.clone(),
            source: e.into(),
        })?;

        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");

        // Drain stderr for as long as ssh runs. Two reasons, and the first is
        // the load-bearing one: a pipe nobody reads fills, and ssh then blocks
        // writing to it — a connection that hangs rather than fails. The second
        // is that this is where the reason lives; SFTP can only report that the
        // subsystem did not start.
        let collected = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&collected);
        // Signals that stderr has hit EOF, which happens when ssh exits — so
        // waiting on it is how we know every last word has been collected.
        let (drained_tx, drained_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            // Bytes, decoded leniently: a line that was not UTF-8 (a remote
            // shell's startup noise) used to end this loop, and ssh's own
            // explanation after it was lost. And only the last
            // `STDERR_KEPT` bytes: the session lives for days, and a chatty
            // config (`LogLevel DEBUG`) grew one string without limit.
            let mut reader = BufReader::new(stderr);
            let mut line = Vec::new();
            while matches!(reader.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
                if let Ok(mut buf) = sink.lock() {
                    if !buf.is_empty() {
                        buf.push_str("; ");
                    }
                    buf.push_str(String::from_utf8_lossy(&line).trim());
                    if buf.len() > STDERR_KEPT {
                        let mut cut = buf.len() - STDERR_KEPT;
                        while !buf.is_char_boundary(cut) {
                            cut += 1;
                        }
                        buf.drain(..cut);
                    }
                }
                line.clear();
            }
            let _ = drained_tx.send(());
        });

        let reason_from_ssh = |collected: &Arc<Mutex<String>>| {
            collected.lock().ok().map(|b| b.clone()).unwrap_or_default()
        };

        let connect = Sftp::new(stdin, stdout, SftpOptions::default());
        tokio::pin!(connect);

        // Race the handshake against ssh dying, and against the clock.
        //
        // Racing the child is not belt and braces, it is the whole thing:
        // `Sftp::new` waits for a protocol greeting and does **not** notice that
        // the process it is reading from has gone. An unresolvable hostname —
        // where ssh prints one line and exits within milliseconds — hung until
        // the caller's own timeout, which for the daemon meant a job stuck in
        // `running` for thirty seconds and a test that failed with no clue why.
        //
        // Measured on 2026-11-21 with this arm removed, on a multi-thread
        // runtime like the daemon's: 0.15.8 hung for the full CONNECT_TIMEOUT
        // three times in three; 0.15.12, whose #190 fixed the hang upstream,
        // failed in 10 ms five times in five. So the library now notices by
        // itself. The arm stays: it costs nothing, and it is what holds if a
        // dying ssh ever leaves the pipe open.
        let outcome = tokio::select! {
            result = &mut connect => Some(result),
            _ = child.wait() => None,
            () = tokio::time::sleep(CONNECT_TIMEOUT) => {
                let _ = child.start_kill();
                return Err(TransportError::Connect {
                    host: target.host.clone(),
                    source: format!(
                        "ssh did not finish connecting within {}s. {}",
                        CONNECT_TIMEOUT.as_secs(),
                        {
                            let said = reason_from_ssh(&collected);
                            if said.is_empty() {
                                "It said nothing.".to_owned()
                            } else {
                                format!("It said: {said}")
                            }
                        }
                    )
                    .into(),
                });
            }
        };

        match outcome {
            Some(Ok(sftp)) => Ok(Self {
                sftp,
                child,
                stderr: collected,
                host: target.host.clone(),
                ledger: crate::resume::Ledger::default_dir(),
            }),
            // The handshake failed, or ssh exited before there was one. Either
            // way the explanation is on stderr, and waiting for that stream to
            // end is what guarantees we have all of it — reporting "the
            // subsystem failed to start" while the real reason is still in
            // flight is how a client earns a reputation for useless errors.
            other => {
                let _ = tokio::time::timeout(DRAIN_GRACE, drained_rx).await;
                let said = reason_from_ssh(&collected);
                if !said.is_empty() {
                    // ssh's words win. It knows about refused connections,
                    // changed host keys and expired certificates; the SFTP layer
                    // knows only that no bytes arrived.
                    return Err(TransportError::Connect {
                        host: target.host.clone(),
                        source: said.into(),
                    });
                }
                Err(match other {
                    Some(Err(e)) => TransportError::Subsystem {
                        host: target.host.clone(),
                        source: e.into(),
                    },
                    // Silent and gone. Rare, and worth saying plainly rather
                    // than dressing up as a protocol error.
                    _ => TransportError::Connect {
                        host: target.host.clone(),
                        source: "ssh exited without starting the sftp subsystem, and \
                                 without saying why"
                            .into(),
                    },
                })
            }
        }
    }

    /// Keep resume records in `dir` instead of the state directory, for tests.
    pub fn set_resume_dir(&mut self, dir: std::path::PathBuf) {
        self.ledger = crate::resume::Ledger::at(dir);
    }

    /// Whether the server will confirm a write has reached its disk.
    ///
    /// `fsync@openssh.com` is an extension. OpenSSH's own sftp-server has
    /// offered it for years, but a server without it commits an upload on the
    /// server's word rather than on its disk — worth being able to ask about,
    /// and worth a test noticing if it ever stops being available.
    #[must_use]
    pub fn supports_fsync(&self) -> bool {
        self.sftp.support_fsync()
    }

    /// Whatever `ssh` has written to stderr on this session so far.
    ///
    /// Kept available after connecting because a session can fail later — a
    /// dropped link, a server that goes away — and ssh usually says why there
    /// too.
    #[must_use]
    pub fn diagnostics(&self) -> String {
        self.stderr
            .lock()
            .ok()
            .map(|b| b.clone())
            .unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl Transport for SystemSsh {
    fn describe(&self) -> &'static str {
        "system ssh (/usr/bin/ssh + sftp subsystem)"
    }

    async fn create_dir(&mut self, path: &str) -> Result<(), TransportError> {
        // Walk down creating each level. `already exists` is success, not an
        // error, and it is indistinguishable from a race with someone else
        // creating it — which is also success, for our purposes.
        let mut so_far = String::new();
        for segment in path.split('/') {
            if segment.is_empty() {
                // A leading empty segment is the root, which exists by
                // definition; a doubled slash is a typo we can ignore.
                if so_far.is_empty() {
                    so_far.push('/');
                }
                continue;
            }
            // Only between segments: a relative path stays relative. Pushing
            // one onto an empty start made `uploads/x` into `/uploads/x`.
            if !so_far.is_empty() && !so_far.ends_with('/') {
                so_far.push('/');
            }
            so_far.push_str(segment);

            let mut fs = self.sftp.fs();
            match fs.create_dir(&so_far).await {
                Ok(()) => {}
                // Already there is the common case (every level but the last),
                // and SFTP does not distinguish "exists" from other failures
                // reliably across servers — so the check is whether it *is* a
                // directory now, which is the thing the caller actually needs.
                Err(e) => {
                    let is_dir = fs
                        .metadata(&so_far)
                        .await
                        .ok()
                        .and_then(|m| m.file_type().map(|t| t.is_dir()))
                        .unwrap_or(false);
                    if !is_dir {
                        return Err(TransportError::Transfer {
                            path: so_far.clone(),
                            source: e.into(),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    async fn remove_file(&mut self, path: &str) -> Result<(), TransportError> {
        self.sftp
            .fs()
            .remove_file(path)
            .await
            .map_err(|source| TransportError::Remove {
                path: path.to_owned(),
                source: source.into(),
            })
    }

    async fn remove_dir(&mut self, path: &str) -> Result<(), TransportError> {
        self.sftp
            .fs()
            .remove_dir(path)
            .await
            .map_err(|source| TransportError::Remove {
                path: path.to_owned(),
                source: source.into(),
            })
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), TransportError> {
        let failed = |source: openssh_sftp_client::Error| TransportError::Rename {
            from: from.to_owned(),
            to: to.to_owned(),
            source: source.into(),
        };
        let mut fs = self.sftp.fs();
        // Ask before renaming, because the rename itself will not. See the
        // trait: `posix-rename` is an atomic *replace*, so without this the
        // obvious implementation destroys whatever is already called `to`.
        // `symlink_metadata`, because a link pointing nowhere is still
        // something there, and `metadata` (stat) called it free.
        match fs.symlink_metadata(to).await {
            Ok(_) => {
                return Err(TransportError::Exists {
                    path: to.to_owned(),
                })
            }
            Err(openssh_sftp_client::Error::SftpError(
                openssh_sftp_client::error::SftpErrorKind::NoSuchFile,
                _,
            )) => {}
            Err(error) => return Err(failed(error)),
        }
        // A file is linked to its new name and then unlinked from its old
        // one: the link fails by itself if something took the name since the
        // check above, where the rename would have replaced it (2026-12-09).
        // A folder cannot be linked, and keeps the check-then-rename.
        let is_file = fs
            .symlink_metadata(from)
            .await
            .map_err(failed)?
            .file_type()
            .is_some_and(|t| t.is_file());
        if is_file && self.sftp.support_hardlink() {
            match fs.hard_link(from, to).await {
                Ok(()) => {}
                Err(_) if fs.symlink_metadata(to).await.is_ok() => {
                    return Err(TransportError::Exists {
                        path: to.to_owned(),
                    });
                }
                // Never fall back to a replacing rename if something prevented
                // a no-clobber link, including a lost success reply.
                Err(e) => return Err(failed(e)),
            }
            // The server may remove the source and then lose the reply.
            // Rolling back the new name can destroy the only remaining copy.
            return fs.remove_file(from).await.map_err(failed);
        }
        fs.rename(from, to).await.map_err(failed)
    }

    fn check_upload(&self, replace: bool) -> Result<(), &'static str> {
        if replace && !self.sftp.support_posix_rename() {
            return Err(if self.sftp.support_hardlink() {
                "This SFTP server lacks posix-rename for safe replacement. Choose Keep both or ask the administrator to enable posix-rename@openssh.com."
            } else {
                "This SFTP server lacks posix-rename for safe replacement. Ask the administrator to enable posix-rename@openssh.com or use another server."
            });
        }
        if !replace && !self.sftp.support_hardlink() {
            return Err("This SFTP server lacks hardlink for safe new uploads. Ask the administrator to enable hardlink@openssh.com or use another server.");
        }
        Ok(())
    }

    async fn commit_upload(
        &mut self,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<(), TransportError> {
        let failed = |source: openssh_sftp_client::Error| TransportError::Rename {
            from: from.to_owned(),
            to: to.to_owned(),
            source: source.into(),
        };
        self.check_upload(replace)
            .map_err(|message| TransportError::Rename {
                from: from.into(),
                to: to.into(),
                source: message.into(),
            })?;
        if replace {
            self.sftp.fs().rename(from, to).await.map_err(failed)
        } else {
            // POSIX link fails atomically when `to` already exists. The engine
            // cleans the staging link after recording the successful commit.
            self.sftp.fs().hard_link(from, to).await.map_err(failed)
        }
    }

    async fn size_if_present(&mut self, remote: &str) -> Result<Option<u64>, TransportError> {
        // Like a stage, a replacement must be a regular file. lstat
        // distinguishes a dangling link from a genuinely free name.
        self.staged_size(remote).await
    }

    async fn size_of(&mut self, remote: &str) -> Result<u64, TransportError> {
        self.sftp
            .fs()
            .metadata(remote)
            .await
            .map_err(|source| TransportError::Transfer {
                path: remote.to_owned(),
                source: source.into(),
            })?
            .len()
            // SFTP attributes are optional. Absent is not zero — a zero here
            // would render as a finished progress bar for a file that has not
            // moved — so it is an error the caller can choose to ignore.
            .ok_or_else(|| TransportError::Transfer {
                path: remote.to_owned(),
                source: "the server did not report a size".into(),
            })
    }

    async fn file_version(&mut self, remote: &str) -> Result<RemoteVersion, TransportError> {
        self.regular_version(remote)
            .await?
            .ok_or_else(|| TransportError::Changed {
                path: remote.into(),
            })
    }

    async fn realpath(&mut self, path: &str) -> Result<String, TransportError> {
        let resolved =
            self.sftp
                .fs()
                .canonicalize(path)
                .await
                .map_err(|source| TransportError::ListDir {
                    path: path.to_owned(),
                    source: source.into(),
                })?;
        resolved
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| TransportError::NonUtf8 { path: path.into() })
    }

    async fn list_dir(&mut self, path: &str) -> Result<Vec<Entry>, TransportError> {
        self.list_one(path).await
    }

    async fn list_dirs(&mut self, paths: &[String]) -> Vec<Result<Vec<Entry>, TransportError>> {
        let this: &Self = self;
        let futures: Vec<_> = paths.iter().map(|path| this.list_one(path)).collect();
        futures::stream::iter(futures).buffered(4).collect().await
    }

    async fn read_checked(
        &mut self,
        remote: &str,
        check: crate::ReadCheck<'_>,
        length: u64,
        progress: &mut Progress<'_>,
    ) -> Result<Option<RemoteVersion>, TransportError> {
        let version = self.file_version(remote).await?;
        if version.length() != length {
            return Ok(None);
        }
        let file = self
            .sftp
            .open(remote)
            .await
            .map_err(|source| TransportError::Transfer {
                path: remote.to_owned(),
                source: source.into(),
            })?;
        let equal = crate::verify::read(
            remote,
            Box::pin(TokioCompatFile::new(file)),
            check,
            length,
            progress,
        )
        .await?;
        // An open handle can still read the old file after an editor
        // installs another one under the same name.
        Ok((equal && self.file_version(remote).await? == version).then_some(version))
    }

    async fn download(
        &mut self,
        remote: &str,
        local: &Path,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        let xerr = |source: openssh_sftp_client::Error| TransportError::Transfer {
            path: remote.to_owned(),
            source: source.into(),
        };
        let ioerr = |source: std::io::Error| TransportError::Transfer {
            path: local.display().to_string(),
            source: source.into(),
        };

        let meta = self
            .sftp
            .fs()
            .symlink_metadata(remote)
            .await
            .map_err(xerr)?;
        if !meta.file_type().is_some_and(|kind| kind.is_file()) {
            return Err(TransportError::Changed {
                path: remote.into(),
            });
        }
        // No size, no download: the whole check below is against this number,
        // and a guessed 0 failed every attempt with a reason nobody could act
        // on.
        let Some(expected) = meta.len() else {
            return Err(TransportError::Transfer {
                path: remote.to_owned(),
                source: "the server did not report the file's size, so a download \
                         could not be checked"
                    .into(),
            });
        };
        let source = crate::resume::remote_fingerprint(
            &self.host,
            remote,
            expected,
            meta.modified().map(|t| u64::from(t.into_raw())),
        );

        // Resume from whatever a previous attempt already wrote, but only when
        // the ledger says that attempt was copying this same file (`resume.rs`)
        // and the part is no longer than it. Otherwise start again.
        let part = part_path_local(local);
        let key = crate::resume::download_key(&part);
        let part_len = crate::staging::length(&part).await.map_err(ioerr)?;
        let resumed_from =
            if part_len > 0 && part_len <= expected && self.ledger.vouches_for(&key, &source).await
            {
                part_len
            } else {
                0
            };

        // TokioCompatFile is !Unpin, so pin it once here; the AsyncRead/AsyncSeek
        // extension traits then apply to the pinned box.
        let mut src = Box::pin(TokioCompatFile::new(
            self.sftp.open(remote).await.map_err(xerr)?,
        ));
        if resumed_from > 0 {
            src.seek(std::io::SeekFrom::Start(resumed_from))
                .await
                .map_err(ioerr)?;
        }
        let mut dst = crate::staging::open(&part, resumed_from)
            .await
            .map_err(ioerr)?;
        if resumed_from == 0 {
            self.ledger.begin(&key, &source).await;
        }
        let mut done = resumed_from;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = src.read(&mut buf).await.map_err(ioerr)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await.map_err(ioerr)?;
            done += n as u64;
            if progress(done).is_break() {
                // Flush what we have so the part file is a truthful resume point,
                // then stop. Nothing is renamed, so the destination is untouched.
                dst.sync_all().await.map_err(ioerr)?;
                return Err(TransportError::Interrupted {
                    path: local.display().to_string(),
                    bytes_done: done,
                });
            }
        }
        // fsync before the rename, for the same reason the queue does: a rename
        // that lands before the data is a file that looks complete and is not.
        dst.sync_all().await.map_err(ioerr)?;

        // The part file's own length, not our count of what we added to it: the
        // count starts from a number we chose, so checking it checks ourselves.
        let landed = crate::staging::checked_len(&dst, &part)
            .await
            .map_err(ioerr)?;
        if done != expected || landed != expected {
            return Err(TransportError::Verify {
                path: local.display().to_string(),
                expected,
                actual: landed,
            });
        }
        tokio::fs::rename(&part, local).await.map_err(ioerr)?;
        self.ledger.finish(&key).await;
        Ok(Transferred {
            total: done,
            resumed_from,
        })
    }

    async fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        let xerr = |source: openssh_sftp_client::Error| TransportError::Transfer {
            path: remote.to_owned(),
            source: source.into(),
        };
        let ioerr = |source: std::io::Error| TransportError::Transfer {
            path: local.display().to_string(),
            source: source.into(),
        };

        let local_meta = tokio::fs::metadata(local).await.map_err(ioerr)?;
        let expected = local_meta.len();
        let source = crate::resume::local_fingerprint(&local_meta);
        let part = format!("{remote}{PART_SUFFIX}");
        let key = format!("upload {} {part}", self.host);

        let stage = self.staged_size(&part).await?;
        let part_len = stage.unwrap_or(0);
        let resumed_from =
            if part_len > 0 && part_len <= expected && self.ledger.vouches_for(&key, &source).await
            {
                part_len
            } else {
                0
            };

        let mut src = tokio::fs::File::open(local).await.map_err(ioerr)?;
        if resumed_from > 0 {
            src.seek(std::io::SeekFrom::Start(resumed_from))
                .await
                .map_err(ioerr)?;
        }
        // Restart under a new inode. Never truncate through a link.
        if resumed_from == 0 && stage.is_some() {
            self.sftp.fs().remove_file(&part).await.map_err(xerr)?;
        }
        let staged = self
            .sftp
            .options()
            .write(true)
            .create_new(resumed_from == 0)
            .append(resumed_from > 0)
            .open(&part)
            .await
            .map_err(xerr)?;
        if resumed_from == 0 {
            self.ledger.begin(&key, &source).await;
        }
        let mut dst = Box::pin(TokioCompatFile::new(staged));

        let mut done = resumed_from;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = src.read(&mut buf).await.map_err(ioerr)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await.map_err(ioerr)?;
            done += n as u64;
            if progress(done).is_break() {
                dst.flush().await.map_err(ioerr)?;
                return Err(TransportError::Interrupted {
                    path: remote.to_owned(),
                    bytes_done: done,
                });
            }
        }
        dst.flush().await.map_err(ioerr)?;

        // Ask the server to put it on disk before we call it committed.
        //
        // `flush` and `shutdown` only get the bytes *to* the server; without
        // this, a machine that loses power between acknowledging the write and
        // writing the platter comes back with a file we already renamed into
        // place and called complete. The daemon fsyncs its queue file for
        // exactly this reason, and the file the user actually cares about
        // deserves the same treatment.
        //
        // Best effort: `fsync@openssh.com` is an extension, and a server without
        // it is a server whose transfers should still work. OpenSSH's own
        // sftp-server has offered it for years.
        if self.sftp.support_fsync() {
            if let Err(e) = dst.as_mut().as_mut_file().sync_all().await {
                tracing::warn!("the server did not confirm the write reached disk: {e}");
            }
        }

        dst.shutdown().await.map_err(ioerr)?;
        drop(dst);

        // Ask the server how long the part is rather than trusting our count,
        // which started from a number we chose.
        let landed = self
            .staged_size(&part)
            .await?
            .ok_or_else(|| TransportError::Transfer {
                path: remote.to_owned(),
                source: "the server did not report the uploaded file's size, so \
                         nothing was committed"
                    .into(),
            })?;
        if done != expected || landed != expected {
            return Err(TransportError::Verify {
                path: remote.to_owned(),
                expected,
                actual: landed,
            });
        }
        // Uses the posix-rename extension where the server offers it, which
        // overwrites atomically instead of failing when the target exists.
        self.sftp.fs().rename(&part, remote).await.map_err(xerr)?;
        self.ledger.finish(&key).await;
        Ok(Transferred {
            total: done,
            resumed_from,
        })
    }

    async fn close(self: Box<Self>) -> Result<(), TransportError> {
        // Sftp::close flushes and joins its background tasks. Upstream it can
        // PANIC when the session has already died — `Arc::try_unwrap(session)
        // .unwrap()` in src/sftp.rs, present through 0.15.11 and fixed by our
        // openssh-rust/openssh-sftp-client#214 in 0.15.12 — but only on the
        // `openssh` feature's `Sftp::from_session` path, which this crate no
        // longer builds (checked 2026-11-02). Kept as a guard anyway: closing a
        // session *because* it failed is the case we hit most, and it is the
        // recovery path the whole product is built on.
        //
        // tokio::spawn contains a panic as a JoinError instead of unwinding into
        // our caller, which turns an upstream crash into an ordinary error. The
        // session is being discarded either way; the only thing lost is the tidy
        // shutdown, which a dead connection has already lost.
        let Self {
            sftp,
            mut child,
            stderr,
            ..
        } = *self;
        // Bounded, both: on a dead link the close waits on a server that will
        // never answer, and ssh on TCP retransmission for up to fifteen
        // minutes. The engine closes a failed session in line, so an unbounded
        // close held the worker — and every job behind it — that long
        // (2026-12-09). Past the limit ssh is killed, which is what a dead
        // session gets anyway.
        let closed = match tokio::time::timeout(CLOSE_TIMEOUT, async {
            tokio::spawn(async move { sftp.close().await }).await
        })
        .await
        {
            Ok(closed) => closed,
            Err(_) => Ok(Err(openssh_sftp_client::Error::IOError(
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the server did not acknowledge the close",
                ),
            ))),
        };

        // Closing the SFTP side shuts ssh's stdin, so ssh exits on its own.
        // Waited on rather than left to `kill_on_drop`, because a reaped child
        // is the difference between a daemon that runs for a week and one that
        // accumulates zombies for a week.
        if tokio::time::timeout(CLOSE_TIMEOUT, child.wait())
            .await
            .is_err()
        {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }

        let said = stderr.lock().ok().map(|b| b.clone()).unwrap_or_default();
        match closed {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(TransportError::Close { source: e.into() }),
            Err(join) if join.is_panic() => Err(TransportError::Close {
                source: if said.is_empty() {
                    "the SFTP session panicked while closing, which \
                     openssh-sftp-client does when the connection is already gone"
                        .into()
                } else {
                    // ssh usually explains what actually went wrong first.
                    said.into()
                },
            }),
            Err(join) => Err(TransportError::Close {
                source: join.into(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unconfirmed_unlink_must_never_remove_the_last_name() {
        let Some(server) = [
            "/usr/lib/ssh/sftp-server",
            "/usr/lib/openssh/sftp-server",
            "/usr/libexec/openssh/sftp-server",
        ]
        .into_iter()
        .find(|p| Path::new(p).is_file()) else {
            eprintln!("SKIP: needs the OpenSSH sftp-server executable");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old");
        let new = dir.path().join("new");
        std::fs::write(&old, b"the only copy").unwrap();
        let mut child = tokio::process::Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sftp_rename_fixture.py"))
            .arg(server)
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let sftp = tokio::time::timeout(
            CLOSE_TIMEOUT,
            Sftp::new(
                child.stdin.take().unwrap(),
                child.stdout.take().unwrap(),
                SftpOptions::default(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let mut session = Box::new(SystemSsh {
            sftp,
            child,
            stderr: Arc::default(),
            host: "fixture".into(),
            ledger: crate::resume::Ledger::at(dir.path().join("resume")),
        });
        let result = tokio::time::timeout(CLOSE_TIMEOUT, session.rename("old", "new"))
            .await
            .unwrap();
        session.close().await.unwrap();
        assert!(result.is_err());
        assert!(!old.exists());
        assert_eq!(
            std::fs::read(new).expect("the new name was the only remaining copy"),
            b"the only copy"
        );
    }

    #[test]
    fn a_host_that_ssh_would_read_as_an_option_is_refused() {
        assert!(check_host("-oProxyCommand=sh -c id").is_err());
        assert!(check_host("-F/tmp/x").is_err());
        assert!(check_host("prod box").is_err());
        assert!(check_host("prod\n").is_err());
        assert!(check_host("").is_err());
        assert!(check_host("prod").is_ok());
        assert!(check_host("deploy@prod-1.example.com").is_ok());
        assert!(check_host("[::1]").is_ok());
    }
}
