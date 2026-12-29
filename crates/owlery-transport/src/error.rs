// SPDX-License-Identifier: GPL-3.0-or-later

//! The library's error type. thiserror, not anyhow: callers (the daemon, the
//! UI) need to match on *which* step failed to choose a user-facing message,
//! and anyhow would reduce that to string inspection.

/// Underlying causes are boxed rather than typed as `openssh::Error` /
/// `openssh_sftp_client::Error`, so the public error stays arm-agnostic — a
/// revived pure-Rust arm must not force a breaking change here. The full chain
/// is still reachable through `std::error::Error::source` for logs.
type Source = Box<dyn std::error::Error + Send + Sync + 'static>;

/// What went wrong, keyed by the step that failed — that is the granularity the
/// UI actually branches on.
///
/// There is deliberately no `HostKeyMismatch` variant yet. With the system-ssh
/// arm the mismatch is decided by `ssh(1)` under `StrictHostKeyChecking=yes`
/// and surfaces as a failed [`Connect`](TransportError::Connect) whose cause
/// carries ssh's stderr; classifying it would mean string-matching stderr,
/// which is version- and locale-fragile. When a host-key alarm is
/// built, add the variant *with* whatever detection it actually needs — not a
/// guess now.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TransportError {
    /// The ssh session itself could not be established: resolution, network,
    /// authentication, or a host-key failure. Host-key failures land here *by
    /// design* — strict checking makes them a hard connect error, never a
    /// silent accept.
    #[error("could not connect to {host}")]
    Connect { host: String, source: Source },

    /// Connected, but the SFTP subsystem did not come up — usually a server
    /// with sftp disabled. Distinct from `Connect` because the fix is on the
    /// server, not in the user's ssh_config.
    #[error("connected to {host}, but the sftp subsystem failed to start")]
    Subsystem { host: String, source: Source },

    #[error("A name in {path} is not valid UTF-8. Rename it on the server before continuing.")]
    NonUtf8 { path: String },

    #[error("The FTP server returned an unreadable entry for {path}. Check the file or folder with another client before retrying.")]
    IncompleteFtpListing { path: String },

    #[error("could not list {path}")]
    ListDir { path: String, source: Source },

    /// A file or directory could not be removed.
    ///
    /// Separate from [`ListDir`](TransportError::ListDir) and
    /// [`Transfer`](TransportError::Transfer) because the UI branches on it:
    /// a delete that failed leaves the file exactly where it was, which is the
    /// one reassurance worth saying out loud, and neither of the other two
    /// carries that meaning.
    #[error("could not delete {path}")]
    Remove { path: String, source: Source },

    /// A rename did not happen.
    ///
    /// Carries both ends: "could not rename" without saying what it was going
    /// to be called is a sentence the user cannot check against what they
    /// typed.
    #[error("could not rename {from} to {to}")]
    Rename {
        from: String,
        to: String,
        source: Source,
    },

    /// The destination is already taken, and the caller asked not to replace it.
    ///
    /// A typed variant rather than a message, because this is the one failure
    /// the caller must be able to *recognise* — a rename that silently replaced
    /// what was there would be the exact thing the conflict dialog exists to
    /// prevent, and `openssh-sftp-client`'s `rename` does replace, using the
    /// `posix-rename` extension where the server offers it. Refusing here is
    /// what makes "nothing is replaced without being asked" true for renames
    /// too, and it is typed so the UI can offer the choice rather than print an
    /// error.
    #[error("{path} already exists")]
    Exists { path: String },

    /// A precondition failed locally or the server explicitly refused
    /// it. A lost reply after a possible mutation is a different error.
    #[error(
        "{path} changed on the server. Refresh and compare both versions before trying again."
    )]
    Changed { path: String },

    /// Shutdown did not complete cleanly. Nothing to retry — this exists so
    /// the caller can log it instead of losing it.
    #[error("error while closing the session")]
    Close { source: Source },

    /// Bytes stopped moving part-way. The partial data is still on disk in a
    /// `.filepart` file, so a retry resumes rather than restarting — the whole
    /// reason transfers are staged instead of written in place.
    #[error("transferring {path}: {source}")]
    Transfer { path: String, source: Source },

    /// The caller asked to stop part-way, by returning `Break` from the progress
    /// callback. Not a failure: the `.filepart` holds everything transferred so
    /// far, so the next attempt resumes from `bytes_done`. Callers should
    /// distinguish this from [`TransportError::Transfer`] — one is a decision,
    /// the other is a problem.
    #[error("{path}: interrupted after {bytes_done} bytes")]
    Interrupted { path: String, bytes_done: u64 },

    /// The transfer finished but the destination is not the size the source
    /// claimed. Nothing is committed: the `.filepart` is left alone and the
    /// final path is untouched.
    ///
    /// A partial or zero-byte file must never
    /// appear at the destination. This variant is how that is enforced rather
    /// than hoped for.
    #[error("{path}: expected {expected} bytes, got {actual} — refusing to commit")]
    Verify {
        path: String,
        expected: u64,
        actual: u64,
    },
}

/// What actually went wrong, separated from which operation hit it.
///
/// The whole point of this type is that it is decided by **downcasting**, never
/// by reading a message. `TransportError` already refuses to classify host-key
/// failures by matching ssh's stderr because that is version- and
/// locale-fragile, and a server's `ErrMsg` is exactly the same trap: it is
/// free text, chosen by whichever sftp-server implementation answered, and it
/// carries an RFC-1766 language tag precisely because it is allowed to be in
/// another language. So this reads the *typed* status code and nothing else.
///
/// The set is small because SFTP v3's is: `NoSuchFile`, `PermDenied`,
/// `Failure`, `BadMessage`, `OpUnsupported`. There is deliberately no
/// `DirectoryNotEmpty` — OpenSSH's sftp-server answers a non-empty `RMDIR` with
/// the catch-all `Failure`, so a variant claiming to know that would be a guess
/// wearing a type. [`Reason::Refused`] is what we honestly know, and the
/// sentence for it hedges in words instead of lying in a type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reason {
    /// The path is not there.
    NotFound,
    /// Refused on permissions, by the server or the local filesystem.
    Denied,
    /// Something is already at the destination.
    AlreadyThere,
    /// The server does not implement this operation.
    Unsupported,
    /// The local disk is full.
    NoSpace,
    /// The connection went away part-way through.
    Disconnected,
    /// The server said no without saying why — SFTP's catch-all.
    Refused,
    /// The server's TLS certificate is not one this computer trusts. Its own
    /// reason because the fix is nowhere near the password or the path: the
    /// certificate has to be installed in the system store, or the server has
    /// to present one that is.
    Certificate,
    /// Nothing above fits, or there was no cause to inspect.
    Unknown,
}

fn reason_of_sftp(e: &openssh_sftp_client::Error) -> Option<Reason> {
    use openssh_sftp_client::error::SftpErrorKind;
    match e {
        openssh_sftp_client::Error::SftpError(kind, _) => Some(match kind {
            SftpErrorKind::NoSuchFile => Reason::NotFound,
            SftpErrorKind::PermDenied => Reason::Denied,
            SftpErrorKind::OpUnsupported => Reason::Unsupported,
            // `Failure` is the catch-all the spec tells servers to use when
            // nothing more specific fits, and `BadMessage` reaches a user as
            // the same thing: the server would not do it.
            _ => Reason::Refused,
        }),
        _ => None,
    }
}

/// The three-digit FTP reply in this error's chain, read from the reply
/// itself: suppaftp files codes it has no name for (522 among them) under
/// `Status::Unknown`, but the reply text still begins with the number.
fn ftp_reply_code(e: &TransportError) -> Option<u16> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(err) = cur {
        if let Some(suppaftp::FtpError::UnexpectedResponse(r)) = err.downcast_ref() {
            return r.body.get(..3)?.iter().try_fold(0u16, |n, &b| {
                b.is_ascii_digit().then(|| n * 10 + u16::from(b - b'0'))
            });
        }
        cur = err.source();
    }
    None
}

/// Classify an FTP failure by its **reply code**, never by the text beside it.
///
/// Same rule as the SFTP side, and FTP makes the case for it even harder: the
/// text after a reply code is explicitly for humans and explicitly the server's
/// own words (RFC 959 §4.2), so it is chosen by the administrator as often as
/// by the software and may be in any language. The three-digit code is the part
/// that means something.
///
/// The mapping is small because FTP's useful codes are few, and the shape of it
/// is dominated by one fact: **550 is the catch-all.** "No such file", "you may
/// not", "the directory is not empty" and "I would rather not" all come back as
/// 550 from a conforming server. So it maps to [`Reason::Refused`] and the
/// sentence hedges in words, exactly as SFTP's `Failure` does — a `NotFound`
/// here would be a guess wearing a type, and the guess would be wrong precisely
/// when the real answer was "permission denied", which is the one a user can
/// act on.
fn reason_of_ftp(e: &suppaftp::FtpError) -> Reason {
    use suppaftp::Status;
    match e {
        // The socket, not the protocol: a dropped link, a refused connection, a
        // timeout. Already classified better one layer down.
        suppaftp::FtpError::ConnectionError(io) => reason_of_io(io),
        suppaftp::FtpError::UnexpectedResponse(r) => match r.status {
            // 530 is the login refusal and 532 is "you need an account to
            // store files"; both are, to the person reading, permission.
            Status::NotLoggedIn | Status::StoringNeedAccount | Status::InvalidCredentials => {
                Reason::Denied
            }
            // The only code in the protocol that names a full disk.
            Status::ExceededStorage => Reason::NoSpace,
            // The server does not implement it, or does not implement it for
            // this argument. Distinct from a refusal because the fix is a
            // different server, not a different permission.
            Status::BadCommand
            | Status::NotImplemented
            | Status::NotImplementedParameter
            | Status::CommandNotImplemented => Reason::Unsupported,
            // The control or data connection went away mid-command. 421 is the
            // server closing on us, 425 is a data connection that never opened,
            // 426 is one that died part-way.
            Status::NotAvailable
            | Status::CannotOpenDataConnection
            | Status::TransferAborted
            | Status::HostUnavailable => Reason::Disconnected,
            // 550 and the rest of the "not taken" family: the server said no.
            // What it would not say is why.
            Status::FileUnavailable
            | Status::BadFilename
            | Status::RequestFileActionIgnored
            | Status::ActionAborted
            | Status::RequestedActionNotTaken
            | Status::PageTypeUnknown
            | Status::BadArguments
            | Status::BadSequence => Reason::Refused,
            _ => Reason::Unknown,
        },
        // A malformed reply, an address that would not parse, a data connection
        // opened twice: all of them are bugs somewhere rather than conditions a
        // sentence could usefully name.
        // native-tls's own error, wrapped by the crate. Every certificate
        // problem arrives this way; the string inside is OpenSSL's and is not
        // read.
        suppaftp::FtpError::SecureError(_) => Reason::Certificate,
        _ => Reason::Unknown,
    }
}

fn reason_of_io(e: &std::io::Error) -> Reason {
    use std::io::ErrorKind;
    // ENOSPC by number, because `ErrorKind::StorageFull` is still unstable and
    // the errno is not going to change.
    if e.raw_os_error() == Some(28) {
        return Reason::NoSpace;
    }
    match e.kind() {
        ErrorKind::NotFound => Reason::NotFound,
        ErrorKind::PermissionDenied => Reason::Denied,
        ErrorKind::AlreadyExists => Reason::AlreadyThere,
        ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof => {
            Reason::Disconnected
        }
        _ => Reason::Unknown,
    }
}

impl TransportError {
    /// Classify this failure by walking its own cause chain and downcasting.
    ///
    /// Walks rather than checking only the immediate source: the sftp client
    /// wraps its own errors, and a chain that gained a layer should not silently
    /// turn every message back into "something went wrong".
    #[must_use]
    pub fn reason(&self) -> Reason {
        if matches!(self, TransportError::Exists { .. }) {
            return Reason::AlreadyThere;
        }
        let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(self);
        while let Some(e) = cur {
            if let Some(sftp) = e.downcast_ref::<openssh_sftp_client::Error>() {
                if let Some(reason) = reason_of_sftp(sftp) {
                    return reason;
                }
            }
            if let Some(ftp) = e.downcast_ref::<suppaftp::FtpError>() {
                return reason_of_ftp(ftp);
            }
            // We listed the directory ourselves and it had something in it, so
            // for once this is not a guess about what a 550 meant. It still
            // reaches the user as `Refused`, whose sentence for a delete
            // already says the useful thing about folders — one wording for
            // both arms beats a second one that could drift.
            if e.downcast_ref::<crate::ftp::NotEmpty>().is_some() {
                return Reason::Refused;
            }
            if let Some(status) = e.downcast_ref::<crate::http_store::HttpStatus>() {
                return match status.0 {
                    401 | 403 => Reason::Denied,
                    404 => Reason::NotFound,
                    405 | 501 => Reason::Unsupported,
                    409 | 412 => Reason::Refused,
                    507 => Reason::NoSpace,
                    _ => Reason::Unknown,
                };
            }
            if e.downcast_ref::<crate::http_store::Unsupported>().is_some() {
                return Reason::Unsupported;
            }
            if let Some(io) = e.downcast_ref::<std::io::Error>() {
                // The SFTP stream's reads and writes wrap the client's own
                // error in an `io::Error` of kind `Other`, and that wrapper's
                // `source()` is not where it keeps it: `get_ref()` is. Without
                // looking there, a server's "permission denied" mid-upload
                // read as an unknown failure (2026-12-09).
                if let Some(sftp) = io
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<openssh_sftp_client::Error>())
                {
                    if let Some(reason) = reason_of_sftp(sftp) {
                        return reason;
                    }
                }
                return reason_of_io(io);
            }
            cur = e.source();
        }
        Reason::Unknown
    }
}

/// The failure, in a sentence aimed at the person who has to do something about
/// it.
///
/// Unreadable errors are a common complaint about transfer clients, and the
/// measured example was ours: navigating into an
/// unreadable directory said `could not list /srv/uploads: Sftp server reported
/// error kind PermDenied, msg: Err Message: Permission denied, Language Tag:`.
/// Every word after the colon is a library talking to itself.
///
/// This does **not** replace [`describe`]. The two have different readers: this
/// is what goes on screen, `describe` is what goes in the log and the tooltip,
/// and throwing the chain away would leave nobody able to debug a report. The
/// callers show one and record the other.
///
/// Where the cause *is* the message — a failed connection, where ssh's own
/// stderr says the useful thing — this falls through to [`describe`] rather than
/// replacing a real explanation with a vaguer one.
#[must_use]
pub fn plain(e: &TransportError) -> String {
    if ftp_reply_code(e) == Some(522) {
        // RFC 4217's "TLS on the data connection failed". In practice this is
        // a server that insists the data connection resume the control
        // connection's TLS session (vsftpd's `require_ssl_reuse`, on by
        // default), which the TLS library under suppaftp cannot do. Without
        // this sentence the user saw "the server would not open /". Keep
        // the server's policy intact and suggest an encrypted alternative.
        return "The FTPS server refused the encrypted data connection. It may require TLS \
                session reuse (vsftpd’s require_ssl_reuse), which Owlery does not support yet. \
                Try SFTP or use an FTPS client that supports session reuse."
            .to_owned();
    }
    let reason = e.reason();
    match e {
        // ssh said something specific and it is better than anything we would
        // write. Classifying it would mean matching stderr; showing it is free.
        // The chain, for the SSH arm: ssh's own words are the reason and they
        // are already a sentence. For the two FTP failures a person can act on,
        // the sentence is ours — what arrives from OpenSSL is
        // `error:0A000086:SSL routines:tls_post_process_server_certificate:…`,
        // which went on screen once (2026-09-05) and reads as a crash.
        TransportError::Connect { host, .. } => match reason {
            Reason::Certificate => format!(
                "{host} presented a certificate this computer does not trust. FTPS is checked \
                 against the system's trust store, like a browser: a self-signed or private \
                 certificate has to be installed there before Owlery will use it."
            ),
            Reason::Denied => format!("{host} did not accept the user name or password."),
            _ => describe(e),
        },
        TransportError::Close { .. } => describe(e),

        TransportError::Subsystem { host, .. } => format!(
            "Connected to {host}, but it does not offer SFTP. The server may have the sftp \
             subsystem turned off."
        ),

        TransportError::NonUtf8 { .. } | TransportError::IncompleteFtpListing { .. } => {
            e.to_string()
        }
        TransportError::ListDir { path, .. } => match reason {
            Reason::Denied => {
                format!("You do not have permission to open {path} on the server.")
            }
            Reason::NotFound => format!("{path} is not on the server any more."),
            Reason::Disconnected => {
                format!("The connection dropped while opening {path}.")
            }
            _ => format!("The server would not open {path}."),
        },

        TransportError::Remove { path, .. } => match reason {
            // The genuinely useful part, and the thing that catches people out:
            // deleting needs write permission on the *folder*, not the file.
            Reason::Denied => format!(
                "You do not have permission to delete {path}. Deleting needs write permission \
                 on the folder it is in, not on the file itself."
            ),
            Reason::NotFound => format!("{path} was already gone."),
            // Hedged in words rather than claimed in a type: OpenSSH answers a
            // non-empty rmdir with the same catch-all as everything else.
            Reason::Refused => format!(
                "The server would not delete {path}. If it is a folder, it may still have \
                 something in it."
            ),
            _ => format!("The server would not delete {path}."),
        },

        TransportError::Rename { from, to, .. } => match reason {
            Reason::Denied => format!(
                "You do not have permission to rename {from}. Renaming needs write permission \
                 on the folder it is in."
            ),
            Reason::NotFound => format!("{from} is not there any more."),
            _ => format!("The server would not rename {from} to {to}."),
        },

        TransportError::Exists { path } => {
            format!("{path} already exists, and nothing was replaced.")
        }

        TransportError::Transfer { path, .. } => match reason {
            Reason::Denied => format!("You do not have permission to write {path}."),
            Reason::NotFound => format!("{path} is not there any more."),
            Reason::NoSpace => format!("There is no space left to write {path}."),
            // True because of the `.filepart` staging, and worth saying: it is
            // the difference between "start again" and "press retry".
            Reason::Disconnected => format!(
                "The connection dropped while transferring {path}. What arrived is kept, so \
                 retrying carries on from there."
            ),
            _ => format!("Could not transfer {path}."),
        },

        // These two already say exactly what happened in plain words, and the
        // numbers in them are the point.
        TransportError::Interrupted { .. }
        | TransportError::Verify { .. }
        | TransportError::Changed { .. } => e.to_string(),
    }
}

/// Flatten an error and everything under it into one line.
///
/// [`TransportError`]'s Display is only ever the summary — `Connect`'s is
/// literally "could not connect to X" — and the cause underneath is where `ssh`
/// says what actually went wrong. Showing only the top line hands the user a
/// sentence they cannot act on, which is no better than showing none.
///
/// Lives here rather than in a caller because there are now two callers: the
/// daemon writes it into the queue's failure field, and the window shows it to
/// a human. Two copies would drift, and the one that drifted would be the one
/// the user reads.
///
/// Causes already contained in an earlier line are skipped: `thiserror` types
/// commonly interpolate their source into their own Display, and repeating it
/// makes the chain look like a stutter.
#[must_use]
pub fn describe(e: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![e.to_string()];
    let mut cur = e.source();
    while let Some(c) = cur {
        let s = c.to_string();
        if !parts.iter().any(|p| p.contains(&s)) {
            parts.push(s);
        }
        cur = c.source();
    }
    parts.join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("inner cause")]
    struct Inner;

    #[derive(Debug, thiserror::Error)]
    #[error("outer failed")]
    struct Outer(#[source] Inner);

    /// A `std::io::Error` of a given kind, boxed the way the transport boxes one.
    fn io(kind: std::io::ErrorKind) -> Source {
        Box::new(std::io::Error::new(kind, "from the filesystem"))
    }

    fn sftp(kind: openssh_sftp_client::error::SftpErrorKind) -> openssh_sftp_client::Error {
        let message = serde_json::from_str(r#"["Zugriff verweigert","de"]"#).unwrap();
        openssh_sftp_client::Error::SftpError(kind, message)
    }

    /// The SFTP file stream reports the server's answer inside an
    /// `io::Error`, where `source()` does not find it. The transfer arm sees
    /// this shape and the others see the bare error. Both must read the same.
    #[test]
    fn a_server_refusal_inside_an_io_error_keeps_its_reason() {
        use openssh_sftp_client::error::SftpErrorKind;
        for (kind, reason) in [
            (SftpErrorKind::PermDenied, Reason::Denied),
            (SftpErrorKind::NoSuchFile, Reason::NotFound),
            (SftpErrorKind::OpUnsupported, Reason::Unsupported),
            (SftpErrorKind::Failure, Reason::Refused),
        ] {
            let sources: [Source; 2] = [
                Box::new(sftp(kind)),
                Box::new(std::io::Error::other(sftp(kind))),
            ];
            for source in sources {
                let e = TransportError::Transfer {
                    path: "/srv/report".to_owned(),
                    source,
                };
                assert_eq!(e.reason(), reason, "{kind:?}: {}", describe(&e));
            }
        }
        let denied = TransportError::Transfer {
            path: "/srv/report".to_owned(),
            source: Box::new(std::io::Error::other(sftp(SftpErrorKind::PermDenied))),
        };
        assert_eq!(
            plain(&denied),
            "You do not have permission to write /srv/report."
        );
    }

    #[test]
    fn an_untrusted_certificate_is_a_sentence_and_not_openssl_talking() {
        let e = TransportError::Connect {
            host: "files.example.com".to_owned(),
            source: Box::new(suppaftp::FtpError::SecureError(
                "error:0A000086:SSL routines:tls_post_process_server_certificate:certificate \
                 verify failed"
                    .to_owned(),
            )),
        };
        assert_eq!(e.reason(), Reason::Certificate);
        let shown = plain(&e);
        assert!(
            shown.contains("certificate this computer does not trust"),
            "{shown}"
        );
        assert!(!shown.contains("SSL routines"), "{shown}");
        assert!(
            describe(&e).contains("SSL routines"),
            "the log still gets the chain"
        );
    }

    #[test]
    fn a_server_that_wants_tls_session_reuse_is_named_as_such() {
        let e = TransportError::ListDir {
            path: "/".to_owned(),
            source: Box::new(suppaftp::FtpError::UnexpectedResponse(
                suppaftp::types::Response::new(
                    suppaftp::Status::Unknown,
                    b"522 SSL connection failed: session reuse required\r\n".to_vec(),
                ),
            )),
        };
        assert!(plain(&e).contains("require_ssl_reuse"), "{}", plain(&e));
        assert!(plain(&e).contains("SFTP"));
        assert!(!plain(&e).contains("turn that setting off"));
        let other = TransportError::ListDir {
            path: "/".to_owned(),
            source: Box::new(suppaftp::FtpError::UnexpectedResponse(
                suppaftp::types::Response::new(
                    suppaftp::Status::FileUnavailable,
                    b"550 no\r\n".to_vec(),
                ),
            )),
        };
        assert!(!plain(&other).contains("require_ssl_reuse"));
    }

    #[test]
    fn a_local_failure_is_classified_by_kind_not_by_message() {
        let denied = TransportError::Transfer {
            path: "/srv/app.js".to_owned(),
            source: io(std::io::ErrorKind::PermissionDenied),
        };
        assert_eq!(denied.reason(), Reason::Denied);
        assert_eq!(
            plain(&denied),
            "You do not have permission to write /srv/app.js."
        );

        let gone = TransportError::ListDir {
            path: "/srv/uploads".to_owned(),
            source: io(std::io::ErrorKind::NotFound),
        };
        assert_eq!(plain(&gone), "/srv/uploads is not on the server any more.");
    }

    #[test]
    fn a_full_disk_is_recognised_by_errno_not_by_an_unstable_error_kind() {
        // `ErrorKind::StorageFull` is still unstable; ENOSPC is 28 and always
        // will be. A transfer that failed for want of space and said "could not
        // transfer" would send the user looking in the wrong place entirely.
        let full = TransportError::Transfer {
            path: "/home/u/big.iso".to_owned(),
            source: Box::new(std::io::Error::from_raw_os_error(28)),
        };
        assert_eq!(full.reason(), Reason::NoSpace);
        assert_eq!(
            plain(&full),
            "There is no space left to write /home/u/big.iso."
        );
    }

    #[test]
    fn a_dropped_connection_says_that_retrying_carries_on() {
        // True only because transfers stage through `.filepart`, and worth
        // saying: it is the difference between "start again" and "press retry".
        let cut = TransportError::Transfer {
            path: "app.js".to_owned(),
            source: io(std::io::ErrorKind::ConnectionReset),
        };
        assert_eq!(cut.reason(), Reason::Disconnected);
        assert!(
            plain(&cut).contains("What arrived is kept"),
            "{}",
            plain(&cut)
        );
    }

    #[test]
    fn a_delete_that_was_refused_says_where_the_permission_has_to_be() {
        // The thing that actually catches people out: deleting needs write
        // permission on the folder, not on the file.
        let denied = TransportError::Remove {
            path: "/srv/www/index.html".to_owned(),
            source: io(std::io::ErrorKind::PermissionDenied),
        };
        assert!(
            plain(&denied).contains("write permission on the folder"),
            "{}",
            plain(&denied)
        );
    }

    #[test]
    fn a_refusal_with_no_reason_hedges_in_words_rather_than_lying_in_a_type() {
        // OpenSSH answers a non-empty rmdir with the catch-all `Failure`, so we
        // cannot *know* it is a non-empty folder. A `DirectoryNotEmpty` variant
        // would be a guess wearing a type.
        let refused = TransportError::Remove {
            path: "/srv/www/old".to_owned(),
            source: io(std::io::ErrorKind::Other),
        };
        assert_eq!(refused.reason(), Reason::Unknown);
        assert!(plain(&refused).contains("would not delete"));
    }

    #[test]
    fn nothing_a_user_reads_is_library_boilerplate() {
        // The measured regression this exists to prevent:
        // "could not list /srv/uploads: Sftp server reported error kind
        // PermDenied, msg: Err Message: Permission denied, Language Tag:".
        for e in [
            TransportError::ListDir {
                path: "/srv/uploads".to_owned(),
                source: io(std::io::ErrorKind::PermissionDenied),
            },
            TransportError::Remove {
                path: "/srv/x".to_owned(),
                source: io(std::io::ErrorKind::PermissionDenied),
            },
            TransportError::Rename {
                from: "/srv/a".to_owned(),
                to: "/srv/b".to_owned(),
                source: io(std::io::ErrorKind::PermissionDenied),
            },
            TransportError::Transfer {
                path: "/srv/c".to_owned(),
                source: io(std::io::ErrorKind::PermissionDenied),
            },
        ] {
            let said = plain(&e);
            for leak in [
                "Sftp server",
                "Err Message",
                "Language Tag",
                "ErrorKind",
                "os error",
            ] {
                assert!(!said.contains(leak), "{leak:?} leaked into: {said}");
            }
            assert!(
                said.ends_with('.'),
                "a sentence shown to a person ends like one: {said}"
            );
            assert!(
                said.chars().next().is_some_and(char::is_uppercase),
                "...and starts like one: {said}"
            );
        }
    }

    #[test]
    fn a_failed_connection_keeps_sshs_own_words() {
        // ssh's stderr is the useful part and better than anything we would
        // write, so this is the one case that deliberately does not get a
        // sentence of ours. Classifying it would mean matching stderr.
        let e = TransportError::Connect {
            host: "prod".to_owned(),
            source: Box::new(Inner),
        };
        assert_eq!(plain(&e), describe(&e));
        assert!(plain(&e).contains("inner cause"));
    }

    #[test]
    fn an_error_with_nothing_underneath_is_not_guessed_at() {
        let e = TransportError::Verify {
            path: "app.js".to_owned(),
            expected: 10,
            actual: 4,
        };
        assert_eq!(e.reason(), Reason::Unknown);
        // Verify already says the useful thing in numbers, so it is left alone.
        assert_eq!(plain(&e), e.to_string());
    }

    #[test]
    fn an_existing_destination_is_classified_without_a_cause_to_inspect() {
        let e = TransportError::Exists {
            path: "/srv/report.txt".to_owned(),
        };
        assert_eq!(e.reason(), Reason::AlreadyThere);
        assert_eq!(
            plain(&e),
            "/srv/report.txt already exists, and nothing was replaced."
        );
    }

    /// An `FtpError` carrying one reply code, boxed the way the FTP arm boxes one.
    fn ftp(code: u32) -> Source {
        Box::new(suppaftp::FtpError::UnexpectedResponse(
            suppaftp::types::Response::new(
                suppaftp::Status::from(code),
                b"whatever the server felt like saying".to_vec(),
            ),
        ))
    }

    #[test]
    fn an_ftp_failure_is_classified_by_its_reply_code() {
        // 530 is the login refusal, and the only reading a person can act on is
        // permission.
        let denied = TransportError::ListDir {
            path: "/srv/uploads".to_owned(),
            source: ftp(530),
        };
        assert_eq!(denied.reason(), Reason::Denied);
        assert_eq!(
            plain(&denied),
            "You do not have permission to open /srv/uploads on the server."
        );

        // 552 is the only code in the protocol that names a full disk.
        let full = TransportError::Transfer {
            path: "/srv/big.iso".to_owned(),
            source: ftp(552),
        };
        assert_eq!(full.reason(), Reason::NoSpace);

        // 425 is a data connection that never opened; 426 is one that died.
        for cut in [425, 426, 421] {
            let e = TransportError::Transfer {
                path: "app.js".to_owned(),
                source: ftp(cut),
            };
            assert_eq!(e.reason(), Reason::Disconnected, "{cut}");
        }

        // 502 means the server does not implement it — a different server, not
        // a different permission.
        let missing = TransportError::Remove {
            path: "/srv/x".to_owned(),
            source: ftp(502),
        };
        assert_eq!(missing.reason(), Reason::Unsupported);
    }

    #[test]
    fn ftps_catch_all_is_not_read_as_a_missing_file() {
        // 550 is "no such file" AND "permission denied" AND "the directory is
        // not empty" AND "I would rather not". Claiming `NotFound` would be a
        // guess wearing a type, and it would be wrong in exactly the case a
        // user could have done something about.
        let refused = TransportError::Remove {
            path: "/srv/www/old".to_owned(),
            source: ftp(550),
        };
        assert_eq!(refused.reason(), Reason::Refused);
        let said = plain(&refused);
        assert!(said.contains("may still have something in it"), "{said}");
        assert!(!said.contains("550"), "{said}");
        assert!(!said.contains("whatever the server felt like"), "{said}");
    }

    #[test]
    fn a_directory_we_listed_ourselves_is_still_reported_in_the_shared_words() {
        // The FTP arm checks emptiness itself rather than trusting `RMD` to
        // refuse, so unlike the SFTP case this is not a guess. It reaches the
        // user through the same sentence anyway: two wordings for one situation
        // is one that eventually drifts.
        let e = TransportError::Remove {
            path: "/srv/www/old".to_owned(),
            source: Box::new(crate::ftp::NotEmpty),
        };
        assert_eq!(e.reason(), Reason::Refused);
        assert!(plain(&e).contains("may still have something in it"));
        // ...and the log still gets the fact we actually established.
        assert!(describe(&e).contains("not empty"), "{}", describe(&e));
    }

    #[test]
    fn the_chain_is_joined_shallowest_first() {
        assert_eq!(describe(&Outer(Inner)), "outer failed: inner cause");
    }

    #[test]
    fn a_cause_already_quoted_by_its_parent_is_not_repeated() {
        // Transfer's Display interpolates {source}, so a naive walk would print
        // the cause twice in one line.
        let e = TransportError::Transfer {
            path: "app.js".to_owned(),
            source: Box::new(Inner),
        };
        assert_eq!(describe(&e), "transferring app.js: inner cause");
    }

    #[test]
    fn an_error_with_no_cause_is_just_itself() {
        let e = TransportError::Verify {
            path: "app.js".to_owned(),
            expected: 10,
            actual: 4,
        };
        assert_eq!(describe(&e), e.to_string());
    }
}
