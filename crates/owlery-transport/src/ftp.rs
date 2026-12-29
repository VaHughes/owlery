// SPDX-License-Identifier: GPL-3.0-or-later

//! Arm B: FTP and FTPS, the legacy checkbox.
//!
//! SFTP stays the headline. This exists because the target
//! user is frequently *given* an FTP account by a host they do not control, and
//! a client that cannot open it is a client they cannot use — not because FTP
//! is a protocol worth recommending. Everything here is behind [`Transport`],
//! so nothing above this file knows which arm it is talking to.
//!
//! # The crate, and what it costs us
//!
//! [`suppaftp`](https://crates.io/crates/suppaftp), with the `tokio` and
//! `tokio-async-native-tls` features.
//!
//! * **`tokio`, not `smol`.** suppaftp ships two async arms. The daemon is
//!   already a tokio runtime; the smol arm would put a second executor in the
//!   same process for the sake of one legacy protocol, and every transfer here
//!   would cross between them.
//! * **`native-tls`, not `rustls`.** This is the interesting one, because it
//!   looks like the less modern answer and is the one that matches invariant
//!   13. On Linux `native-tls` *is* OpenSSL, which reads the distro's trust
//!   store — `/etc/ssl/certs`, maintained by the distribution and shared with
//!   everything else on the machine, and configured by `/etc/ssl/openssl.cnf`,
//!   which is the administrator's file. rustls has no system trust store: we
//!   would have to supply the roots, either as `webpki-roots` (a Mozilla
//!   snapshot compiled into our binary, which goes stale the day we stop
//!   shipping releases) or `rustls-native-certs` (a second dependency that
//!   reimplements reading the store). Either way *we* would be choosing our
//!   users' trust anchors, which is the same thing invariant 13 refuses to do
//!   for SSH host keys. Legacy FTPS is also exactly where obsolete TLS versions
//!   and odd certificates live, and OpenSSL's compatibility knobs are the
//!   administrator's to turn; rustls's minimums are not.
//!
//! **What this changes: `owlery-transport` now links a TLS stack.** Invariant
//! 13 says we own no crypto — we spawn `ssh(1)` and let OpenSSH own the
//! cryptography and the host-key policy — and that is still true of the SFTP
//! arm. It is not true here, and the reason it is acceptable here and was not
//! there is that there is no equivalent move available. There is no ubiquitous
//! `ftps(1)` with a stable machine-readable interface to spawn: `lftp` and
//! `curl` exist, but their scripting surfaces are output formats, not
//! protocols, and driving a transfer through one means parsing human text for
//! progress and errors. The alternatives were therefore *link TLS* or *offer
//! plain FTP only*, and shipping only the unencrypted half of a legacy
//! protocol would be worse than either. The blast radius is bounded: the crypto
//! is confined to this arm, and a build that never constructs an [`Ftp`] never
//! executes a byte of it.
//!
//! # What FTP cannot do, said out loud
//!
//! Every method of [`Transport`] is implemented, but three of them are weaker
//! here than over SFTP and the difference is documented at each one rather than
//! papered over:
//!
//! * [`Ftp::realpath`] resolves **directories only**, by `CWD` + `PWD`, and
//!   unlike `SSH_FXP_REALPATH` it therefore *does* prove the directory exists.
//! * FTP cannot guarantee an atomic replace. We ask the server to rename
//!   once. If it refuses, we leave the destination and the part alone.
//! * Resuming a download needs `REST`, which is optional. When a server does
//!   not advertise it we start again from zero rather than produce a file that
//!   is quietly wrong.

use crate::{
    listing_order, Entry, Progress, RemoteVersion, Transferred, Transport, TransportError,
};
use std::path::{Path, PathBuf};
use suppaftp::async_native_tls::{Certificate, TlsConnector};
use suppaftp::tokio::{AsyncNativeTlsConnector, AsyncNativeTlsFtpStream};
use suppaftp::types::FileType;
use suppaftp::FtpError;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// Suffix for in-progress transfers.
///
/// The same string as the SFTP arm's, deliberately: the two arms can be pointed
/// at the same local directory, and a download that failed under one and was
/// retried under the other should resume rather than start again.
const PART_SUFFIX: &str = ".filepart";

/// The registered FTP control port. Exposed because a connect sheet has to put
/// *something* in the port box, and hard-coding 21 in the window would be a
/// copy of a fact that lives here.
pub const DEFAULT_PORT: u16 = 21;

/// How long the whole connect — TCP, TLS, login — gets before we give up.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How much to move per round trip. Matches the SFTP arm for the same reason:
/// large enough to keep the socket fed, small enough that progress stays live.
const CHUNK: usize = 64 * 1024;

/// How long one read or write on a data connection may wait for the other
/// end. FTP has no keepalive of its own, so a link that died silently left a
/// transfer waiting on TCP, deaf to Pause and Cancel, for as long as the
/// kernel took to give up — fifteen minutes and more (2026-12-09).
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How long `QUIT` may take before the session is simply dropped.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// One data-connection read or write, bounded by [`IDLE_TIMEOUT`].
async fn idle_bounded<T>(
    op: impl std::future::Future<Output = std::io::Result<T>>,
) -> std::io::Result<T> {
    tokio::time::timeout(IDLE_TIMEOUT, op)
        .await
        .unwrap_or_else(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("nothing moved for {}s", IDLE_TIMEOUT.as_secs()),
            ))
        })
}

/// FTP's "file unavailable". Only this reply can indicate absence, but
/// it can also mean inaccessible. Cross-check before allowing a rename.
fn is_absent(e: &FtpError) -> bool {
    matches!(e, FtpError::UnexpectedResponse(r) if r.status == suppaftp::Status::FileUnavailable)
}

/// A transfer is incomplete until the server confirms it. Keep the same
/// deadline on the last reply as on a stalled data socket.
async fn finish_transfer(
    finish: impl std::future::Future<Output = Result<(), FtpError>>,
) -> Result<(), FtpError> {
    tokio::time::timeout(IDLE_TIMEOUT, finish)
        .await
        .unwrap_or_else(|_| {
            Err(FtpError::ConnectionError(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the server did not confirm the transfer in time",
            )))
        })
}

/// A directory that still has something in it.
///
/// A marker type rather than a message, so [`TransportError::reason`] can
/// classify it by downcasting — the rule the whole error module is built on.
/// It exists because this is one thing FTP lets us know that SFTP does not: we
/// list the directory ourselves before asking the server to remove it, whereas
/// OpenSSH's sftp-server answers a non-empty `RMDIR` with its catch-all and
/// leaves us guessing.
#[derive(Debug, thiserror::Error)]
#[error("the directory is not empty")]
pub(crate) struct NotEmpty;

/// What the window must show a person before Owlery will speak FTP in the clear.
///
/// Data, not a dialog. The wording lives here, next to the code that decides
/// whether the connection is encrypted, and is unit-tested — invariant 3, the
/// same reason `hostkey_view` decides what the host-key alarm says and the
/// widget only renders it. A warning written in `owlery-gtk` would be a promise
/// stored somewhere no test of the transport could check.
///
/// It is also the **acknowledgement token**. [`Protection::Plaintext`] can only
/// be built from one of these, and [`FtpTarget::plaintext`] takes the host name
/// *out of* it, so there is no way to open an unencrypted connection to a host
/// without having first constructed the warning that names that host. See
/// [`FtpTarget::plaintext`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaintextWarning {
    host: String,
}

/// Which way an unencrypted-connection prompt must point when it opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaintextChoice {
    /// Go ahead in the clear.
    Proceed,
    /// Do not connect.
    Cancel,
}

impl PlaintextWarning {
    /// Build the warning for `host`.
    ///
    /// The only constructor, on purpose. Compare `Semantic::for_background` in
    /// `owlery-theme`: a type whose single entry point is the safe one cannot
    /// be reached the unsafe way by a later edit.
    #[must_use]
    pub fn for_host(host: &str) -> Self {
        Self {
            host: host.to_owned(),
        }
    }

    /// The host this warning is about. A warning is not transferable: see
    /// [`FtpTarget::plaintext`].
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The one line that has to be read even if nothing else is.
    #[must_use]
    pub fn headline(&self) -> String {
        "This connection is not encrypted.".to_owned()
    }

    /// What is actually at stake, in the words a person can act on.
    ///
    /// Names the host, because "this connection" is not something anyone can
    /// check against what they typed, and says what to ask for instead — a
    /// warning with no way out of it trains people to click through warnings.
    #[must_use]
    pub fn detail(&self) -> String {
        let host = &self.host;
        format!(
            "FTP sends your user name, your password and every byte of every file to {host} as \
             plain text. Anyone who can see the traffic — someone on the same wi-fi, the network \
             you are on, anyone along the route — can read all of it, and can change files while \
             they are in flight. Ask whoever runs {host} whether it offers SFTP or FTPS; both \
             encrypt the whole session."
        )
    }

    /// Label for the button that goes ahead anyway.
    ///
    /// Names the consequence rather than agreeing with the question. "OK"
    /// against a warning is a button people press to make the warning go away.
    #[must_use]
    pub fn proceed_label(&self) -> &'static str {
        "Connect without encryption"
    }

    /// Label for the button that does not.
    #[must_use]
    pub fn cancel_label(&self) -> &'static str {
        "Cancel"
    }

    /// Which button the dialog opens on.
    ///
    /// Always [`PlaintextChoice::Cancel`], and a function rather than a
    /// constant so it is a decision with a test on it. Fails closed, like the
    /// host-key alarm's typed confirmation: the keyboard's most likely
    /// accident — Enter — must not be the one that sends a password across a
    /// network in the clear.
    #[must_use]
    pub fn default_action(&self) -> PlaintextChoice {
        PlaintextChoice::Cancel
    }
}

/// How the control and data channels are protected.
///
/// Not a `bool`, and not an `Option<Tls>`. A flag would have a value that is
/// merely the *first* one — whichever way it defaulted, some future call site
/// would get plaintext by forgetting to think about it, and the failure would
/// be silent. Here the caller has to name which one, and only one of the two
/// names can be written down without first building a [`PlaintextWarning`].
///
/// There is no implicit-FTPS variant yet. Implicit FTPS (TLS from the first
/// byte, conventionally port 990) is deprecated by RFC 4217 in favour of
/// explicit `AUTH TLS`, and suppaftp puts it behind a cargo feature literally
/// called `deprecated`. Adding it is a variant here plus that feature, on the
/// day a real server needs it — not a guess now.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Protection {
    /// FTPS: connect in the clear, then `AUTH TLS` before the login, so no
    /// credential ever crosses unencrypted (RFC 4217). The data channel is
    /// protected too — `PBSZ 0` and `PROT P`, which suppaftp sends as part of
    /// the upgrade.
    ExplicitTls,
    /// No encryption at all.
    ///
    /// Carries the warning that was shown, which is what makes this variant
    /// impossible to reach by accident: it cannot be written down without one.
    Plaintext(PlaintextWarning),
}

/// Where to connect, for the FTP arm.
///
/// A separate type from [`crate::Target`] rather than fields added to it, for
/// the reason `Target`'s own doc gives: `Target` is thin *because* `ssh(1)`
/// resolves the port, the user and the key from `ssh_config`, and growing it is
/// a design smell. FTP has no ssh_config and no resolver — there is nothing to
/// defer to, so every one of those facts has to be carried. Sharing one struct
/// would mean half its fields were meaningless in each arm.
///
/// The password is here for the same structural reason. `ssh` has exactly one
/// hook for asking anything (`SSH_ASKPASS`), which is how the daemon stays the
/// credential authority without the transport ever holding a secret; FTP has no
/// such hook, so the daemon — still the only thing that asks the human — hands
/// the password over directly. It lives as long as the target and no longer,
/// and [`Debug`] is implemented by hand so it cannot reach a log.
#[derive(Clone, PartialEq, Eq)]
pub struct FtpTarget {
    host: String,
    port: u16,
    user: String,
    password: String,
    protection: Protection,
    trusted: Option<PathBuf>,
}

// By hand, and the whole point of it is the one field that is not printed. A
// derived Debug would put the password into the first `tracing::debug!` anybody
// added, and into any panic message that formatted a target.
impl std::fmt::Debug for FtpTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FtpTarget")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .field("protection", &self.protection)
            .field("trusted", &self.trusted)
            .finish()
    }
}

impl FtpTarget {
    /// An FTPS target: explicit `AUTH TLS`, upgraded before the login.
    #[must_use]
    pub fn ftps(host: &str, port: u16, user: &str, password: &str) -> Self {
        Self {
            host: host.to_owned(),
            port,
            user: user.to_owned(),
            password: password.to_owned(),
            protection: Protection::ExplicitTls,
            trusted: None,
        }
    }

    /// A plain, unencrypted FTP target.
    ///
    /// Takes the warning **by value**, and takes the host name out of it rather
    /// than as a separate argument. That is the whole safety mechanism, and it
    /// is worth being explicit about why it is shaped this way:
    ///
    /// * There is no argument to get wrong. A `bool encrypted` or an
    ///   `Option<Tls>` has a value that means "in the clear", and any call site
    ///   that forgot to think about it would pick that value silently. Here the
    ///   only way to reach this constructor is to have written
    ///   `PlaintextWarning::for_host(...)`, whose name says what it is for.
    /// * The warning is not transferable. Because `host` comes *from* the
    ///   warning, a warning built for `staging.example.com` cannot be used to
    ///   open a clear connection to `prod.example.com` — there is no way to
    ///   express the mismatch, so there is no mismatch to test for.
    /// * The window renders [`PlaintextWarning`] and only calls this if the
    ///   person chose [`PlaintextChoice::Proceed`]. That part is a UI decision
    ///   and lives in the window; what lives here is that skipping it is not
    ///   something the type system will let anyone do by accident.
    #[must_use]
    pub fn plaintext(
        acknowledged: PlaintextWarning,
        port: u16,
        user: &str,
        password: &str,
    ) -> Self {
        Self {
            host: acknowledged.host().to_owned(),
            port,
            user: user.to_owned(),
            password: password.to_owned(),
            protection: Protection::Plaintext(acknowledged),
            trusted: None,
        }
    }

    /// Also trust the certificate in this PEM file, for this target only.
    ///
    /// The FTPS analogue of `known_hosts`, minus the UI: legacy FTPS servers
    /// very often present a self-signed certificate, and the two ways to cope
    /// are to pin the certificate or to stop checking. There is deliberately no
    /// method here for the second — `native-tls` offers
    /// `danger_accept_invalid_certs`, and a setting that turns verification off
    /// wholesale is how FTPS becomes plain FTP with a padlock drawn on it.
    ///
    /// Additive: the system trust store still applies, so a server with a real
    /// certificate is unaffected.
    #[must_use]
    pub fn trusting(mut self, certificate: PathBuf) -> Self {
        self.trusted = Some(certificate);
        self
    }

    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    #[must_use]
    pub fn user(&self) -> &str {
        &self.user
    }

    #[must_use]
    pub fn protection(&self) -> &Protection {
        &self.protection
    }

    /// The warning this target was built with, when it is a plaintext one.
    ///
    /// For the banner the window keeps up *while connected*, not just the
    /// dialog before it: a decision taken once at connect time is one a person
    /// stops remembering about a minute later, and the files are still crossing
    /// the network in the clear.
    #[must_use]
    pub fn warning(&self) -> Option<&PlaintextWarning> {
        match &self.protection {
            Protection::Plaintext(w) => Some(w),
            Protection::ExplicitTls => None,
        }
    }
}

/// One fact-set from `MLSD`/`MLST`, as much of it as we were told.
///
/// Every field is optional because RFC 3659 makes every fact optional. `None`
/// is "the server did not say", which is a different thing from a zero and must
/// stay different all the way to the UI — see [`Entry::modified`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct Facts {
    name: String,
    is_dir: bool,
    /// True for the `cdir`/`pdir` entries, which are `.` and `..` under another
    /// spelling and are no more a row in a pane than the SFTP ones are.
    is_self_or_parent: bool,
    len: u64,
    mode: Option<u32>,
    modified: Option<i64>,
    unique: Option<String>,
}

/// RFC 3659 `modify` fact — `YYYYMMDDHHMMSS`, optionally `.sss` — to seconds
/// since the epoch.
///
/// Returns `None` for anything that is not exactly that, rather than salvaging
/// what it can. A `modify` we half-understood would produce a date, and a date
/// is what directory comparison uses to decide which side is newer: a wrong one
/// is worse than none, because "we were not told" is a verdict the UI can show
/// and a wrong timestamp is one it cannot detect.
///
/// The time is UTC by specification, so there is no zone to guess at.
fn modify_fact_to_epoch(value: &str) -> Option<i64> {
    let (digits, fraction) = value
        .split_once('.')
        .map_or((value, None), |(s, f)| (s, Some(f)));
    if digits.len() != 14
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || fraction.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    // Jiff checks month lengths and leap years. RFC 3659 also allows
    // second 60, which a civil clock represents as the next whole second.
    let second: i8 = digits[12..14].parse().ok()?;
    if second > 60 {
        return None;
    }
    let dt = jiff::civil::DateTime::new(
        digits[0..4].parse().ok()?,
        digits[4..6].parse().ok()?,
        digits[6..8].parse().ok()?,
        digits[8..10].parse().ok()?,
        digits[10..12].parse().ok()?,
        second.min(59),
        0,
    )
    .ok()?;
    let stamp = jiff::tz::TimeZone::UTC.to_timestamp(dt).ok()?;
    Some(stamp.as_second() + i64::from(second == 60))
}

/// Parse one `MLSD`/`MLST` line.
///
/// Written here rather than taken from `suppaftp::list::ListParser`, which
/// parses the same syntax, for two reasons that are both about honesty:
/// its parser defaults an entry with no `modify` fact to the Unix epoch, which
/// is the "confidently wrong date" this crate has to avoid; and its `UNIX.mode`
/// handler rejects any value that is not three or four characters, which throws
/// away the whole line on a server that writes the mode as `0o755` — pyftpdlib
/// does exactly that, so the rig would have exercised the LIST fallback while
/// looking like it was testing MLSD.
///
/// RFC 3659: `entry = [ facts ] SP pathname`, each fact ending in `;`. So the
/// facts stop at the first `"; "`, and everything after it is the name — which
/// may itself contain spaces, and is taken verbatim.
fn parse_mlsx(line: &str) -> Option<Facts> {
    let (facts, name) = match line.find("; ") {
        Some(i) => (&line[..i + 1], &line[i + 2..]),
        // A line with no facts at all is legal, and is a single leading space
        // followed by the name.
        None => ("", line.strip_prefix(' ')?),
    };
    if name.is_empty() {
        return None;
    }

    let mut out = Facts {
        // The name may arrive as a full path (MLST answers with one); a pane
        // row wants the last component either way.
        name: name.rsplit('/').next().unwrap_or(name).to_owned(),
        is_dir: false,
        is_self_or_parent: false,
        len: 0,
        mode: None,
        modified: None,
        unique: None,
    };

    let mut symlink = false;
    for fact in facts.split(';').filter(|f| !f.is_empty()) {
        let (key, value) = fact.split_once('=')?;
        // Fact names are case-insensitive (RFC 3659 §2.2), and servers disagree
        // about `UNIX.mode` vs `unix.mode` in practice.
        match key.trim().to_ascii_lowercase().as_str() {
            "type" => match value.to_ascii_lowercase().as_str() {
                "dir" => out.is_dir = true,
                "cdir" | "pdir" => {
                    out.is_dir = true;
                    out.is_self_or_parent = true;
                }
                "link" | "symlink" => symlink = true,
                kind if kind.starts_with("os.unix=slink")
                    || kind.starts_with("os.unix=symlink") =>
                {
                    symlink = true
                }
                // `file` and OS-specific types. Anything we do not
                // recognise is listed as a file rather than dropped: a row the
                // user can see and refuse to act on beats a file that is not
                // there.
                _ => {}
            },
            "size" => out.len = value.parse().unwrap_or(0),
            "modify" => out.modified = modify_fact_to_epoch(value),
            "unique" => out.unique = Some(value.to_owned()),
            "unix.mode" => {
                // Octal, possibly with a leading `0`, and possibly written as a
                // Python integer literal (`0o755`) by pyftpdlib. Absent or
                // unreadable stays `None`, which the UI already knows how to
                // show as "we were not told".
                let digits = value
                    .trim()
                    .trim_start_matches("0o")
                    .trim_start_matches("0O");
                out.mode = u32::from_str_radix(digits, 8).ok();
            }
            _ => {}
        }
    }
    if symlink {
        out.mode = Some(0o120000 | (out.mode.unwrap_or_default() & 0o7777));
    }
    Some(out)
}

/// A live FTP or FTPS session. One value per server; get one with
/// [`Ftp::connect`], use it through [`Transport`], hand it back with
/// [`Transport::close`].
pub struct Ftp {
    /// Always the TLS-capable stream type, even for a plaintext session: the
    /// TLS type parameter is what `into_secure` needs, and a session that never
    /// upgrades simply never uses it. One field type, one set of methods, and
    /// no generic leaking into [`Ftp`].
    stream: AsyncNativeTlsFtpStream,
    host: String,
    encrypted: bool,
    /// The server advertised `MLST` in `FEAT`, which is what makes `MLSD`
    /// available (RFC 3659 defines them together).
    machine_listing: bool,
    /// The server advertised `REST`. Without it a download cannot resume.
    can_resume: bool,
    /// What each `.filepart` is a part of (`resume.rs`).
    ledger: crate::resume::Ledger,
    /// `user@host:port`, for resume records: two accounts, or two servers on
    /// one host, can each have a `/backup.tar` that is not the other's.
    origin: String,
    /// A data transfer may have left a reply on the control connection.
    /// Do not use it for another job until we have confirmed completion
    /// or resynchronized after ABOR.
    out_of_step: bool,
}

impl std::fmt::Debug for Ftp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ftp")
            .field("host", &self.host)
            .field("encrypted", &self.encrypted)
            .field("machine_listing", &self.machine_listing)
            .field("can_resume", &self.can_resume)
            .finish()
    }
}

fn part_path_local(local: &Path) -> PathBuf {
    let mut name = local.as_os_str().to_owned();
    name.push(PART_SUFFIX);
    PathBuf::from(name)
}

impl Ftp {
    /// Connect to `target` and log in.
    ///
    /// Inherent rather than a trait method, for the reason [`Transport`]'s docs
    /// give: a constructor returning `Self` cannot be called through `dyn`, so
    /// each arm names its own way in and the daemon boxes the result.
    ///
    /// For [`Protection::ExplicitTls`] the upgrade happens **before** the
    /// login, which is the entire point of explicit FTPS: `AUTH TLS` first
    /// means `USER`/`PASS` cross an encrypted channel.
    pub async fn connect(target: &FtpTarget) -> Result<Self, TransportError> {
        let host = target.host.clone();
        let failed = |source: Box<dyn std::error::Error + Send + Sync>| TransportError::Connect {
            host: host.clone(),
            source,
        };

        let connecting = async {
            let stream =
                AsyncNativeTlsFtpStream::connect((target.host.as_str(), target.port)).await?;

            let mut stream = match &target.protection {
                Protection::ExplicitTls => {
                    let mut tls = TlsConnector::new();
                    if let Some(pem) = &target.trusted {
                        let bytes = tokio::fs::read(pem).await.map_err(|e| {
                            FtpError::SecureError(format!(
                                "could not read the pinned certificate {}: {e}",
                                pem.display()
                            ))
                        })?;
                        let cert = Certificate::from_pem(&bytes)
                            .map_err(|e| FtpError::SecureError(e.to_string()))?;
                        tls = tls.add_root_certificate(cert);
                    }
                    stream
                        .into_secure(AsyncNativeTlsConnector::from(tls), &target.host)
                        .await?
                }
                Protection::Plaintext(_) => stream,
            };
            // Connect the data channel to the address the control channel
            // reached, not to whatever `PASV` names. A server behind NAT names
            // its private address and every transfer timed out; a hostile one
            // could name any machine this computer can reach. Set after
            // `into_secure`, which does not carry it over.
            stream.set_passive_nat_workaround(true);

            stream
                .login(target.user.as_str(), target.password.as_str())
                .await?;

            // Binary, always, and before anything else asks a question about a
            // file. In ASCII mode a server is entitled to rewrite line endings
            // in flight and `SIZE` is entitled to refuse — so the transfer would
            // corrupt files and the progress bar would have nothing to measure
            // against.
            stream.transfer_type(FileType::Binary).await?;

            // FEAT is optional (RFC 2389) and a server that has never heard of
            // it answers 500. That is not a failure: it means "nothing
            // advertised", so we fall back to LIST and to non-resumable
            // downloads, which is what an old server can actually do.
            let features = stream.feat().await.unwrap_or_default();
            let advertises = |name: &str| features.keys().any(|k| k.eq_ignore_ascii_case(name));
            let machine_listing = advertises("MLST");
            let can_resume = advertises("REST");

            // Ask for the facts we actually use.
            //
            // A server sends only the facts it has switched on, and the default
            // set (RFC 3659 §7.8) does not include `UNIX.mode` — so without
            // this, every listing over FTPS comes back with no permissions at
            // all, silently, and the pane's mode column is empty against a
            // server that was perfectly willing to fill it. The offered set is
            // in the FEAT reply, marked with `*` for the ones already on;
            // asking for a fact the server never offered is how you get a 501,
            // so this intersects rather than sends a wish list.
            if machine_listing {
                let offered = features
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("MLST"))
                    .and_then(|(_, v)| v.clone())
                    .unwrap_or_default();
                let wanted = ["type", "size", "modify", "unique", "unix.mode"];
                let mut selected = String::new();
                for fact in offered.split(';') {
                    let name = fact.trim().trim_end_matches('*');
                    if !name.is_empty() && wanted.iter().any(|w| w.eq_ignore_ascii_case(name)) {
                        selected.push_str(name);
                        selected.push(';');
                    }
                }
                if !selected.is_empty() {
                    // Best effort: a server that refuses simply keeps its
                    // defaults, which is a poorer listing and not a failure.
                    let _ = stream.opts("MLST", Some(&selected)).await;
                }
            }

            Ok::<_, FtpError>((stream, machine_listing, can_resume))
        };

        let (stream, machine_listing, can_resume) =
            match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
                Ok(Ok(ready)) => ready,
                Ok(Err(e)) => return Err(failed(e.into())),
                Err(_) => {
                    return Err(failed(
                        format!(
                            "the server did not finish connecting within {}s",
                            CONNECT_TIMEOUT.as_secs()
                        )
                        .into(),
                    ))
                }
            };

        Ok(Self {
            stream,
            host,
            encrypted: matches!(target.protection, Protection::ExplicitTls),
            machine_listing,
            can_resume,
            ledger: crate::resume::Ledger::default_dir(),
            origin: format!("{}@{}:{}", target.user, target.host, target.port),
            out_of_step: false,
        })
    }

    /// Refuse to use a control connection that is out of step.
    fn in_step(&self) -> Result<(), TransportError> {
        if !self.out_of_step {
            return Ok(());
        }
        Err(TransportError::Connect {
            host: self.host.clone(),
            source: Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "the previous FTP transfer has an unconfirmed reply, so this session is no longer usable",
            )),
        })
    }

    /// Keep resume records in `dir` instead of the state directory, for tests.
    pub fn set_resume_dir(&mut self, dir: std::path::PathBuf) {
        self.ledger = crate::resume::Ledger::at(dir);
    }

    /// Whether this session is encrypted.
    ///
    /// Asked by the window so a plaintext session can carry a visible mark for
    /// as long as it is open, rather than only at the moment it was opened.
    #[must_use]
    pub fn is_encrypted(&self) -> bool {
        self.encrypted
    }

    /// Whether the server will let a download resume (`REST`).
    ///
    /// Worth being able to ask: on a server without it, a dropped 2 GB transfer
    /// costs the whole 2 GB again, and that is a fact about the server the
    /// user may want to know before starting.
    #[must_use]
    pub fn supports_resume(&self) -> bool {
        self.can_resume
    }

    /// What the server says about one path, or `None` if there is nothing there.
    ///
    /// `MLST` where the server has it, because it answers in one round trip and
    /// says whether the thing is a directory. The fallback is the old two-step
    /// every FTP client has: `SIZE` succeeds only for a file, and `CWD`
    /// succeeds only for a directory. `CWD` is the reason the working directory
    /// is saved and restored — a probe that moves the session is a probe that
    /// breaks the next relative path somebody uses.
    async fn stat(&mut self, path: &str) -> Result<Option<Facts>, TransportError> {
        if self.machine_listing {
            return match self.stream.mlst(Some(path)).await {
                Ok(line) => parse_mlsx(&line).map(Some).ok_or_else(|| {
                    TransportError::IncompleteFtpListing {
                        path: path.to_owned(),
                    }
                }),
                // 550 is FTP's catch-all and covers "not there". Anything
                // else — a dropped connection, a 421, a refusal — is not an
                // answer to the question. Read as "not there", a conflict
                // check let an upload overwrite a file it never saw
                // (2026-12-09).
                Err(e) if is_absent(&e) => Ok(None),
                Err(source) => Err(TransportError::ListDir {
                    path: path.to_owned(),
                    source: source.into(),
                }),
            };
        }

        match self.stream.size(path).await {
            Ok(len) => {
                return Ok(Some(Facts {
                    name: path.rsplit('/').next().unwrap_or(path).to_owned(),
                    is_dir: false,
                    is_self_or_parent: false,
                    len: len as u64,
                    mode: None,
                    modified: None,
                    unique: None,
                }))
            }
            // A reply means the server is there to ask `CWD` next. No reply
            // means nothing below can be believed either.
            Err(e) if is_absent(&e) => {}
            Err(source) => {
                return Err(TransportError::ListDir {
                    path: path.to_owned(),
                    source: source.into(),
                })
            }
        }

        let here = self
            .stream
            .pwd()
            .await
            .map_err(|source| TransportError::ListDir {
                path: path.to_owned(),
                source: source.into(),
            })?;
        let is_dir = match self.stream.cwd(path).await {
            Ok(()) => true,
            Err(e) if is_absent(&e) => false,
            Err(source) => {
                return Err(TransportError::ListDir {
                    path: path.to_owned(),
                    source: source.into(),
                })
            }
        };
        if is_dir {
            self.stream
                .cwd(&here)
                .await
                .map_err(|source| TransportError::ListDir {
                    path: here.clone(),
                    source: source.into(),
                })?;
            return Ok(Some(Facts {
                name: path.rsplit('/').next().unwrap_or(path).to_owned(),
                is_dir: true,
                is_self_or_parent: false,
                len: 0,
                mode: None,
                modified: None,
                unique: None,
            }));
        }
        Ok(None)
    }
}

#[async_trait::async_trait]
impl Transport for Ftp {
    fn reusable(&self) -> bool {
        !self.out_of_step
    }

    fn describe(&self) -> &'static str {
        // Two strings, not one with a flag interpolated, because this is what
        // lands in a log line and "ftp" and "ftps" must never be a substring
        // apart. A reader skimming for whether a session was encrypted should
        // not have to parse a sentence.
        if self.encrypted {
            "ftps (explicit AUTH TLS, RFC 4217)"
        } else {
            "ftp (no encryption)"
        }
    }

    async fn list_dir(&mut self, path: &str) -> Result<Vec<Entry>, TransportError> {
        self.in_step()?;
        let err = |source: FtpError| TransportError::ListDir {
            path: path.to_owned(),
            source: source.into(),
        };

        let mut entries = Vec::new();
        // A mirror must not treat an unreadable row as a deleted file.
        let incomplete = || TransportError::IncompleteFtpListing {
            path: path.to_owned(),
        };
        // MLSD first, always, when the server has it. LIST's output has no
        // specification — it is `ls` output, whichever `ls` the server grew up
        // with — and its dates are the worst part: the common Unix form omits
        // the year for recent files, so every parser guesses one.
        //
        // A server that advertised MLST in FEAT and then refuses MLSD is
        // lying, but it is a lie we can survive by falling back to LIST rather
        // than failing the listing.
        let machine = if self.machine_listing {
            self.stream.mlsd(Some(path)).await.ok()
        } else {
            None
        };

        match machine {
            Some(lines) => {
                for line in lines {
                    let facts = parse_mlsx(&line).ok_or_else(incomplete)?;
                    if facts.is_self_or_parent || facts.name == "." || facts.name == ".." {
                        continue;
                    }
                    if !crate::is_entry_name(&facts.name) {
                        return Err(incomplete());
                    }
                    entries.push(Entry {
                        name: facts.name,
                        len: facts.len,
                        is_dir: facts.is_dir,
                        mode: facts.mode,
                        modified: facts.modified,
                    });
                }
            }
            None => {
                for line in self.stream.list(Some(path)).await.map_err(err)? {
                    // Some Unix LIST responses start with the block total.
                    if line
                        .strip_prefix("total ")
                        .is_some_and(|v| v.trim().parse::<u64>().is_ok())
                    {
                        continue;
                    }
                    let file = suppaftp::list::ListParser::parse_posix(&line)
                        .or_else(|_| suppaftp::list::ListParser::parse_dos(&line))
                        .map_err(|_| incomplete())?;
                    if file.name() == "." || file.name() == ".." {
                        continue;
                    }
                    if !crate::is_entry_name(file.name()) {
                        return Err(incomplete());
                    }
                    entries.push(Entry {
                        name: file.name().to_owned(),
                        len: file.size() as u64,
                        is_dir: file.is_directory(),
                        mode: if file.is_symlink() {
                            Some(0o120000 | mode_of(&file).unwrap_or_default())
                        } else {
                            mode_of(&file)
                        },
                        // **Deliberately dropped.** The parser does produce a
                        // time, and it cannot be trusted: the usual Unix LIST
                        // line writes `Mar  3 09:12` for anything recent, with
                        // no year, so the year is inferred — and the inference
                        // is wrong for half of every December. `None` is the
                        // true statement, and `owlery_gtk::compare` already
                        // treats "not told" as its own verdict rather than
                        // folding it into "unchanged".
                        modified: None,
                    });
                }
            }
        }

        entries.sort_by(listing_order);
        Ok(entries)
    }

    async fn create_dir(&mut self, path: &str) -> Result<(), TransportError> {
        self.in_step()?;
        // Walk down making each level, exactly as the SFTP arm does and for the
        // same reason: there is no "create parents" in the protocol. Already
        // being there is success — a transfer of three files into one new
        // folder must not fail on the second.
        let mut so_far = String::new();
        for segment in path.split('/') {
            if segment.is_empty() {
                if so_far.is_empty() {
                    so_far.push('/');
                }
                continue;
            }
            if !so_far.ends_with('/') {
                so_far.push('/');
            }
            so_far.push_str(segment);

            if let Err(e) = self.stream.mkdir(&so_far).await {
                // FTP answers "already exists" with 550, the same code it uses
                // for "no" in general, so the question we can actually answer
                // is whether it is a directory now.
                let is_dir = self
                    .stat(&so_far)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|f| f.is_dir);
                if !is_dir {
                    return Err(TransportError::Transfer {
                        path: so_far.clone(),
                        source: e.into(),
                    });
                }
            }
        }
        Ok(())
    }

    async fn remove_file(&mut self, path: &str) -> Result<(), TransportError> {
        self.in_step()?;
        self.stream
            .rm(path)
            .await
            .map_err(|source| TransportError::Remove {
                path: path.to_owned(),
                source: source.into(),
            })
    }

    async fn remove_dir(&mut self, path: &str) -> Result<(), TransportError> {
        self.in_step()?;
        // Check emptiness ourselves, rather than trusting `RMD` to refuse.
        //
        // Over SFTP the refusal is the protocol's — `SSH_FXP_RMDIR` is
        // specified to fail on a non-empty directory, which is what makes
        // "expand the tree, deepest first" a plan the *server* checks. RFC 959
        // never says that about `RMD`. Every server anyone still runs does
        // refuse, but "every server we know of" is not the same guarantee, and
        // the thing on the other side of the gap is a tree deleted without
        // being kept (invariant 10). One listing is a cheap price for making
        // the check ours.
        //
        // Not atomic with the removal, and cannot be — the same trade as the
        // existence check in `rename`, and losing the race needs a second
        // writer in the same instant, while not checking loses data whenever
        // the server is lenient.
        //
        // A failed or incomplete listing cannot establish emptiness.
        if !self.list_dir(path).await?.is_empty() {
            return Err(TransportError::Remove {
                path: path.to_owned(),
                source: Box::new(NotEmpty),
            });
        }
        self.stream
            .rmdir(path)
            .await
            .map_err(|source| TransportError::Remove {
                path: path.to_owned(),
                source: source.into(),
            })
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), TransportError> {
        self.in_step()?;
        // Ask before renaming, because `RNFR`/`RNTO` will not. RFC 959 leaves
        // the case where the destination exists to the server, and the common
        // answer is a silent replace — the same trap as SFTP's `posix-rename`,
        // reached by a different route. Refusing here is what makes "nothing is
        // replaced without being asked" true for renames over FTP too, and it
        // is typed so the UI can offer the choice rather than print an error.
        //
        // The check is not atomic with the rename and cannot be: FTP has no
        // "rename if absent" either.
        // MLST's 550 alone is ambiguous. Use the same direct lookup and
        // parent listing checks as an addition at a fresh name.
        if self.size_if_present(to).await?.is_some() {
            return Err(TransportError::Exists {
                path: to.to_owned(),
            });
        }
        self.stream
            .rename(from, to)
            .await
            .map_err(|source| TransportError::Rename {
                from: from.to_owned(),
                to: to.to_owned(),
                source: source.into(),
            })
    }

    async fn size_if_present(&mut self, remote: &str) -> Result<Option<u64>, TransportError> {
        self.in_step()?;
        let source = match self.stream.size(remote).await {
            Ok(size) => return Ok(Some(size as u64)),
            Err(e) => e,
        };
        if is_absent(&source) && self.stat(remote).await?.is_none() {
            // A server can say 550 for a file we cannot read. Check both
            // the pathname and the listing before treating it as missing.
            let (parent, name) = remote.rsplit_once('/').unwrap_or((".", remote));
            let entries = self
                .list_dir(if parent.is_empty() { "/" } else { parent })
                .await?;
            if !entries.iter().any(|e| e.name.eq_ignore_ascii_case(name)) {
                return Ok(None);
            }
        }
        Err(TransportError::Transfer {
            path: remote.to_owned(),
            source: source.into(),
        })
    }

    async fn size_of(&mut self, remote: &str) -> Result<u64, TransportError> {
        self.in_step()?;
        // `SIZE` is only meaningful in binary mode — in ASCII a server is
        // entitled to refuse it, because the number of bytes it would send
        // depends on the line endings it decides to write. `connect` sets
        // TYPE I once and nothing changes it.
        self.stream
            .size(remote)
            .await
            .map(|n| n as u64)
            .map_err(|source| TransportError::Transfer {
                path: remote.to_owned(),
                source: source.into(),
            })
    }

    async fn file_version(&mut self, remote: &str) -> Result<RemoteVersion, TransportError> {
        let size = self.size_of(remote).await?;
        let (modified, unique) = if self.machine_listing {
            let facts = self
                .stat(remote)
                .await?
                .filter(|f| {
                    !f.is_dir
                        && !f
                            .mode
                            .is_some_and(|m| !matches!(m & 0o170000, 0 | 0o100000))
                })
                .ok_or_else(|| TransportError::Changed {
                    path: remote.into(),
                })?;
            (facts.modified, facts.unique)
        } else {
            (None, None)
        };
        let modified = match modified {
            Some(time) => Some(time),
            None => self
                .stream
                .mdtm(remote)
                .await
                .ok()
                .and_then(|t| jiff::tz::TimeZone::UTC.to_timestamp(t).ok())
                .map(|t| t.as_second()),
        };
        Ok(RemoteVersion::attributes(size, modified, unique))
    }

    /// Resolve `path` absolutely, **for directories only**.
    ///
    /// A documented divergence from the trait, not an approximation of it. FTP
    /// has no `REALPATH`: the only way to make a server state a canonical path
    /// is to walk into it and ask `PWD`. Two consequences the caller has to
    /// know about, and both are better said than hidden:
    ///
    /// * It fails for a file. The SFTP arm would have answered with the
    ///   canonical spelling of a file's name; here there is nothing to ask.
    /// * Unlike `SSH_FXP_REALPATH`, success *does* prove the directory exists,
    ///   because `CWD` had to succeed. Code that relied on the SFTP reading —
    ///   "this resolves a name and tells you nothing about what is there" —
    ///   is not wrong here, just conservative.
    ///
    /// The session is put back where it was afterwards, including when the
    /// `CWD` fails, so nothing downstream sees the working directory move.
    async fn realpath(&mut self, path: &str) -> Result<String, TransportError> {
        self.in_step()?;
        let err = |source: FtpError| TransportError::ListDir {
            path: path.to_owned(),
            source: source.into(),
        };
        let here = self.stream.pwd().await.map_err(err)?;
        self.stream.cwd(path).await.map_err(err)?;
        let resolved = self.stream.pwd().await;
        // Go back before answering, and prefer the CWD error if both failed:
        // leaving the session parked somewhere the caller did not ask for is a
        // bug that surfaces three operations later, on a relative path.
        self.stream.cwd(&here).await.map_err(err)?;
        resolved.map_err(err)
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
        let failed = |e: FtpError| TransportError::Transfer {
            path: remote.to_owned(),
            source: e.into(),
        };
        // A mismatch or cancellation can leave the remainder of RETR and
        // its final reply unread. Only a confirmed finish permits reuse.
        self.out_of_step = true;
        let mut src = self.stream.retr_as_stream(remote).await.map_err(failed)?;
        if !crate::verify::read(remote, &mut src, check, length, progress).await? {
            return Ok(None);
        }
        finish_transfer(src.finish()).await.map_err(failed)?;
        self.out_of_step = false;
        Ok((self.file_version(remote).await? == version).then_some(version))
    }

    async fn download(
        &mut self,
        remote: &str,
        local: &Path,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        self.in_step()?;
        let xerr = |source: FtpError| TransportError::Transfer {
            path: remote.to_owned(),
            source: source.into(),
        };
        let ioerr = |source: std::io::Error| TransportError::Transfer {
            path: local.display().to_string(),
            source: source.into(),
        };

        let expected = self.stream.size(remote).await.map_err(xerr)? as u64;
        // `MDTM` is an extension. Without it the fingerprint is the size alone,
        // which misses a same-size edit between attempts; said, not hidden.
        let mtime = self
            .stream
            .mdtm(remote)
            .await
            .ok()
            .and_then(|t| jiff::tz::TimeZone::UTC.to_timestamp(t).ok())
            .and_then(|t| u64::try_from(t.as_second()).ok());
        let source = crate::resume::remote_fingerprint(&self.origin, remote, expected, mtime);

        // The part file says how much, and the ledger says of what
        // (`resume.rs`). A part the ledger cannot vouch for, or one longer
        // than the file, is thrown away.
        let part = part_path_local(local);
        let key = crate::resume::download_key(&part);
        let part_len = crate::staging::length(&part).await.map_err(ioerr)?;
        let mut resumed_from =
            if part_len > 0 && part_len <= expected && self.ledger.vouches_for(&key, &source).await
            {
                part_len
            } else {
                0
            };
        // A server with no `REST` cannot start part-way through, and asking it
        // to anyway gets the *whole* file appended to what we already have — a
        // longer file that passes no check we make and is silently corrupt. So
        // throw the partial away and start again. Slower, and true.
        if resumed_from > 0 && !self.can_resume {
            tracing::warn!(
                "{} does not offer REST, so {} restarts from the beginning",
                self.host,
                local.display()
            );
            resumed_from = 0;
        }
        let mut dst = crate::staging::open(&part, resumed_from)
            .await
            .map_err(ioerr)?;
        // Cancellation can drop this future at any await, including
        // between REST and RETR or before the final 226 is read.
        self.out_of_step = true;
        if resumed_from == 0 {
            self.ledger.begin(&key, &source).await;
        } else {
            self.stream
                .resume_transfer(resumed_from as usize)
                .await
                .map_err(xerr)?;
        }

        let mut src = self.stream.retr_as_stream(remote).await.map_err(xerr)?;
        let mut done = resumed_from;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = match idle_bounded(src.read(&mut buf)).await {
                Ok(n) => n,
                Err(e) => {
                    // What did arrive is a resume point only once it is on
                    // disk; the error is the transfer's, not the flush's.
                    let _ = dst.flush().await;
                    return Err(TransportError::Transfer {
                        path: remote.to_owned(),
                        source: e.into(),
                    });
                }
            };
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await.map_err(ioerr)?;
            done += n as u64;
            if progress(done).is_break() {
                // Flush first so the part file is a truthful resume point, then
                // ABOR. Dropping the data connection without aborting leaves
                // the control channel waiting for a completion reply that will
                // never match, which poisons the session for the next command —
                // and the daemon reuses sessions across jobs.
                dst.sync_all().await.map_err(ioerr)?;
                // Even a successful ABOR may have consumed the original
                // transfer's 226, with the abort's 225 still in the pipe.
                // Synchronise with one NOOP. Consume at most one trailing
                // completion and require the 200 for that exact command.
                // Any other reply or a dropped future retires the session.
                let sync = async {
                    use suppaftp::Status;
                    match self.stream.abort(src).await {
                        Ok(()) => {}
                        Err(FtpError::UnexpectedResponse(r))
                            if r.status == Status::DataConnectionOpen => {}
                        Err(_) => return false,
                    }
                    match self.stream.noop().await {
                        Ok(()) => true,
                        Err(FtpError::UnexpectedResponse(r))
                            if matches!(
                                r.status,
                                Status::DataConnectionOpen | Status::ClosingDataConnection
                            ) =>
                        {
                            self.stream.read_response(Status::CommandOk).await.is_ok()
                        }
                        Err(_) => false,
                    }
                };
                self.out_of_step = !tokio::time::timeout(CLOSE_TIMEOUT, sync)
                    .await
                    .unwrap_or(false);
                if self.out_of_step {
                    tracing::warn!(
                        "{}: dropping the FTP session after an unconfirmed abort",
                        self.host
                    );
                }
                return Err(TransportError::Interrupted {
                    path: local.display().to_string(),
                    bytes_done: done,
                });
            }
        }
        dst.sync_all().await.map_err(ioerr)?;

        finish_transfer(src.finish()).await.map_err(xerr)?;
        self.out_of_step = false;

        // The part's own length, not our count, which started from a number
        // we chose.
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
        self.in_step()?;
        let xerr = |source: FtpError| TransportError::Transfer {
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

        // Absent is a fresh start, not an error. Present, it is resumed only
        // when the ledger says it was written from this same file, unchanged,
        // and it is no longer than that file. Otherwise `STOR` below truncates.
        let part_len = self.stream.size(&part).await.map(|n| n as u64).unwrap_or(0);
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

        // `APPE`, not `REST`+`STOR`, to resume an upload. Appending is the
        // portable half of FTP's resume story: `REST` before `STOR` is
        // interpreted as "seek and overwrite" by some servers and refused
        // outright by others, whereas `APPE` means one thing everywhere. It is
        // correct here precisely because the local file is seeked to the same
        // offset the remote part file already holds.
        self.out_of_step = true;
        let mut dst = if resumed_from > 0 {
            self.stream.append_with_stream(&part).await.map_err(xerr)?
        } else {
            self.stream.put_with_stream(&part).await.map_err(xerr)?
        };

        // Record a new identity only after STOR actually opened the stage.
        if resumed_from == 0 {
            self.ledger.begin(&key, &source).await;
        }

        let mut done = resumed_from;
        let mut buf = vec![0u8; CHUNK];
        let mut interrupted = false;
        loop {
            let n = src.read(&mut buf).await.map_err(ioerr)?;
            if n == 0 {
                break;
            }
            idle_bounded(dst.write_all(&buf[..n]))
                .await
                .map_err(|e| TransportError::Transfer {
                    path: remote.to_owned(),
                    source: e.into(),
                })?;
            done += n as u64;
            if progress(done).is_break() {
                interrupted = true;
                break;
            }
        }
        // Finish even on pause. A TLS upload needs close_notify *and* a
        // bounded drain before dropping the socket. Unread tickets used to
        // cause a reset that lost the tail of the file. suppaftp 13 handles
        // both and collects the completion reply in TransferStream::finish.
        idle_bounded(dst.flush()).await.map_err(ioerr)?;
        finish_transfer(dst.finish()).await.map_err(xerr)?;
        self.out_of_step = false;
        if interrupted {
            return Err(TransportError::Interrupted {
                path: remote.to_owned(),
                bytes_done: done,
            });
        }

        // Ask the server how big it thinks the part file is, rather than
        // trusting our own count. `Transferred.total` is what the queue reports
        // and the rename is what commits; a byte count that only we ever
        // checked is a check against ourselves.
        let landed = self.stream.size(&part).await.map_err(xerr)? as u64;
        if landed != expected {
            return Err(TransportError::Verify {
                path: remote.to_owned(),
                expected,
                actual: landed,
            });
        }

        // Never guess why the server refused RNTO. Deleting a destination
        // before retrying the rename can lose it for good (including when
        // the server committed the first rename but its reply was lost).
        self.commit_upload(&part, remote, true).await?;

        self.ledger.finish(&key).await;
        Ok(Transferred {
            total: expected,
            resumed_from,
        })
    }

    async fn commit_upload(
        &mut self,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<(), TransportError> {
        self.in_step()?;
        if !replace {
            return Err(TransportError::Rename { from: from.into(), to: to.into(), source:
                "FTP cannot atomically add a file without replacing a late destination; use SFTP".into() });
        }
        // Never remove the destination to persuade RNTO to work. Servers that
        // refuse replacement must fail closed with both versions intact.
        self.stream
            .rename(from, to)
            .await
            .map_err(|source| TransportError::Rename {
                from: from.to_owned(),
                to: to.to_owned(),
                source: source.into(),
            })
    }

    async fn close(self: Box<Self>) -> Result<(), TransportError> {
        let mut this = *self;
        // QUIT, then let the socket go. A server that has already gone away
        // will fail this, and that is worth reporting rather than losing —
        // but there is nothing to retry, which is what `Close` means.
        if this.out_of_step {
            return Ok(()); // QUIT's reply could not be told from a stale one
        }
        match tokio::time::timeout(CLOSE_TIMEOUT, this.stream.quit()).await {
            Ok(result) => result.map_err(|source| TransportError::Close {
                source: source.into(),
            }),
            // Dropping the session closes the socket, which is all a QUIT to
            // a server that does not answer was going to achieve.
            Err(_) => Ok(()),
        }
    }
}

/// Rebuild raw permission bits from what the LIST parser exposes.
///
/// `suppaftp::list::File` keeps the mode as three permission triples and offers
/// no accessor for the bits, so this puts them back together. Worth doing
/// rather than reporting `None`: the LIST line really did carry the
/// permissions, and dropping them would make the fallback listing look less
/// informative than it is.
fn mode_of(file: &suppaftp::list::File) -> Option<u32> {
    use suppaftp::list::PosixPexQuery::{Group, Others, Owner};
    let mut bits = 0;
    for (who, shift) in [(Owner, 6), (Group, 3), (Others, 0)] {
        if file.can_read(who) {
            bits |= 0o4 << shift;
        }
        if file.can_write(who) {
            bits |= 0o2 << shift;
        }
        if file.can_execute(who) {
            bits |= 0o1 << shift;
        }
    }
    Some(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- the plaintext gate ------------------------------------------------

    #[test]
    fn an_advertised_ftp_link_stays_a_link_in_either_fact_order() {
        for line in [
            "type=link;unix.mode=0777; jump",
            "unix.mode=0777;type=OS.unix=slink:target; jump",
        ] {
            assert_eq!(parse_mlsx(line).unwrap().mode, Some(0o120777));
        }
    }

    #[test]
    fn an_ftps_target_carries_no_warning_and_says_it_is_encrypted() {
        let t = FtpTarget::ftps("files.example.com", DEFAULT_PORT, "u", "p");
        assert_eq!(t.protection(), &Protection::ExplicitTls);
        assert!(t.warning().is_none());
    }

    #[test]
    fn a_plaintext_target_takes_its_host_from_the_warning() {
        // The safety property, stated as a test: the host cannot disagree with
        // the host the warning named, because there is only one of them. A
        // warning shown about staging cannot be spent on production.
        let warning = PlaintextWarning::for_host("legacy.example.com");
        let t = FtpTarget::plaintext(warning.clone(), DEFAULT_PORT, "u", "p");
        assert_eq!(t.host(), "legacy.example.com");
        assert_eq!(t.warning(), Some(&warning));
        assert_eq!(t.protection(), &Protection::Plaintext(warning));
    }

    #[test]
    fn the_prompt_opens_on_cancel() {
        // Fails closed, like the host-key alarm's typed confirmation. Enter is
        // the most likely accident at a dialog, and it must not be the key that
        // sends a password across a network in the clear.
        let w = PlaintextWarning::for_host("legacy.example.com");
        assert_eq!(w.default_action(), PlaintextChoice::Cancel);
    }

    #[test]
    fn the_warning_names_the_host_and_says_what_to_ask_for_instead() {
        let w = PlaintextWarning::for_host("legacy.example.com");
        let detail = w.detail();
        assert!(detail.contains("legacy.example.com"), "{detail}");
        assert!(detail.contains("password"), "{detail}");
        // A warning with no way out of it is a warning people learn to click
        // through. Both alternatives are named.
        assert!(detail.contains("SFTP"), "{detail}");
        assert!(detail.contains("FTPS"), "{detail}");

        for sentence in [w.headline(), detail] {
            assert!(
                sentence.chars().next().is_some_and(char::is_uppercase),
                "starts like a sentence: {sentence}"
            );
            assert!(sentence.ends_with('.'), "ends like one: {sentence}");
        }
        // The button names the consequence rather than agreeing with the
        // question; "OK" is what people press to make a warning go away.
        assert!(
            w.proceed_label().contains("without encryption"),
            "{}",
            w.proceed_label()
        );
    }

    #[test]
    fn a_target_never_prints_its_password() {
        let t = FtpTarget::ftps("files.example.com", 990, "u", "hunter2");
        let shown = format!("{t:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("redacted"), "{shown}");
    }

    // --- MLSD parsing ------------------------------------------------------

    #[test]
    fn a_machine_listing_line_is_read_fact_by_fact() {
        let f = parse_mlsx("type=file;size=2400000;modify=20260901120000;UNIX.mode=0644; app.js")
            .expect("parses");
        assert_eq!(f.name, "app.js");
        assert!(!f.is_dir);
        assert_eq!(f.len, 2_400_000);
        assert_eq!(f.mode, Some(0o644));
        // 2026-09-01T12:00:00Z, checked against `date -u -d '2026-09-01 12:00:00' +%s`.
        assert_eq!(f.modified, Some(1_788_264_000));
    }

    #[test]
    fn a_python_style_mode_is_still_a_mode() {
        // pyftpdlib writes `unix.mode=0o755`, which is Python's integer literal
        // and not the RFC's octal digits. suppaftp's own parser rejects the
        // whole line for it; being stricter than the servers we have to talk to
        // would mean losing every permission bit the rig can show us.
        let f = parse_mlsx(
            "modify=20260903010535;perm=eldfmMTcp;size=0;type=dir;unix.mode=0o755; assets",
        )
        .expect("parses");
        assert!(f.is_dir);
        assert_eq!(f.mode, Some(0o755));
    }

    #[test]
    fn an_entry_with_no_modify_fact_has_no_date() {
        // The requirement this file exists to meet: absent is `None`, never the
        // epoch. A listing that reported every undated file as 1970 would make
        // directory comparison confidently declare the wrong side older.
        let f = parse_mlsx("type=file;size=10; notes.txt").expect("parses");
        assert_eq!(f.modified, None);
    }

    #[test]
    fn an_unreadable_modify_fact_is_not_salvaged() {
        for bad in [
            "type=file;modify=2026; a",
            "type=file;modify=20261301120000; a", // month 13
            "type=file;modify=20260101250000; a", // hour 25
            "type=file;modify=2026010112000x; a", // not a number
            "type=file;modify=; a",
        ] {
            let f = parse_mlsx(bad).unwrap_or_else(|| panic!("parses: {bad}"));
            assert_eq!(f.modified, None, "{bad}");
        }
    }

    #[test]
    fn the_self_and_parent_entries_are_marked_rather_than_named() {
        // A server may spell them `cdir`/`pdir` with a full path as the name,
        // so filtering on the string "." would miss them.
        let this = parse_mlsx("type=cdir;modify=20260101000000; /srv/www").expect("parses");
        assert!(this.is_self_or_parent);
        let up = parse_mlsx("type=pdir; /srv").expect("parses");
        assert!(up.is_self_or_parent);
        let plain = parse_mlsx("type=dir; assets").expect("parses");
        assert!(!plain.is_self_or_parent);
    }

    #[test]
    fn a_name_with_a_space_in_it_survives() {
        let f = parse_mlsx("type=file;size=3; my report.txt").expect("parses");
        assert_eq!(f.name, "my report.txt");
    }

    #[test]
    fn fractional_seconds_are_dropped_not_rejected() {
        assert_eq!(
            modify_fact_to_epoch("20260901120000.123"),
            modify_fact_to_epoch("20260901120000")
        );
    }

    #[test]
    fn invalid_ftp_timestamps_cannot_make_an_older_file_look_newer() {
        for stamp in [
            "20260229010203",
            "20260431010203",
            "20260501010203.",
            "20260501010203.bad",
            "20260501010203.1.2",
        ] {
            assert_eq!(modify_fact_to_epoch(stamp), None, "{stamp}");
        }
        assert_eq!(modify_fact_to_epoch("20161231235960"), Some(1_483_228_800));
    }

    #[test]
    fn the_calendar_agrees_with_known_dates() {
        // Anchors on both sides of the epoch and across a leap day.
        assert_eq!(modify_fact_to_epoch("19700101000000"), Some(0));
        assert_eq!(modify_fact_to_epoch("19691231235959"), Some(-1));
        assert_eq!(modify_fact_to_epoch("20000229120000"), Some(951_825_600));
        assert_eq!(modify_fact_to_epoch("20240229000000"), Some(1_709_164_800));
        assert_eq!(modify_fact_to_epoch("20380119031407"), Some(2_147_483_647));
    }

    // The daemon must be able to hold this arm the same way it holds the other
    // one. A trait change that broke it would otherwise only surface in the
    // daemon.
    #[test]
    fn ftp_is_usable_through_the_trait_object() {
        fn assert_dyn(_: Option<Box<dyn Transport>>) {}
        assert_dyn(None);
        fn takes(_: fn(Ftp) -> Box<dyn Transport>) {}
        takes(|f| Box::new(f));
    }
}
