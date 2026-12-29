// SPDX-License-Identifier: GPL-3.0-or-later

//! Editing a remote file in place.
//!
//! The loop is: fetch the file to a working copy, let the user's own editor
//! open it, and send it back every time they save. What makes it a *feature*
//! rather than two transfers with a person in between is that nothing about it
//! is the user's job to remember — and what makes it safe is that the save back
//! is an ordinary queued upload, so it inherits the snapshot, the journal, the
//! retries and the undo that every other write in this daemon already has.
//!
//! ## Why this lives in the daemon
//!
//! The window could do all of it, and every part of it would be wrong. A watch
//! that lives in the window dies when the window closes, and the thing it was
//! watching is a file somebody is still typing into — so the failure mode is
//! "you closed the file browser, and your last three saves silently did not go
//! to the server". That is precisely the class of surprise invariant 4 exists to
//! rule out, and the answer is the same one: the daemon owns the work, the
//! window watches. The window keeps the one job that really is its own, which is
//! putting the file in front of a human.
//!
//! ## Why it polls, rather than using inotify
//!
//! Not simplicity, though it is simpler. The question a save has to answer is
//! **"is the content different from what the server has"**, and an inotify event
//! does not answer it: editors write files that have not changed (`:w` on an
//! untouched buffer), write them in several chunks, and — most of them, most of
//! the time — write a temp file and rename it over the target, which kills a
//! watch on the file and shows up as nothing at all on the second save. So the
//! digest is the source of truth either way, and inotify would only be an
//! optimisation on *when* to compute it.
//!
//! The cost is bounded by the two-stage check every sync tool uses: a poll is a
//! `stat`, and the contents are hashed only when the size or the mtime moved. In
//! the steady state — an editor open, nothing being typed — a session costs one
//! `stat` per [`INTERVAL`]. A separate remote check runs every
//! [`REMOTE_INTERVAL`], hashing at most [`REMOTE_MAX_BYTES`] as they arrive
//! to detect changes without waiting for a save. Sessions are
//! few and short-lived by nature. If that
//! ever stops being true, inotify is the optimisation, and it would sit *in
//! front of* this rather than replacing it.
//!
//! A save is acted on only once the file has been **stable for a whole poll**,
//! which costs a second and buys the one guarantee that matters: an editor
//! writing in place is not atomic, and uploading the half of a file that had
//! been written when we happened to look is exactly what invariant 15 forbids.
//!
//! ## What stops a save clobbering someone else's work
//!
//! The digest of what was fetched is kept, and a save is refused unless the
//! server's copy still hashes to it. That check is free, which is the reason it
//! is exact rather than a size-and-mtime guess: the engine **already** fetches
//! the copy it is about to replace, because invariant 7 says what gets replaced
//! gets kept, and that fetch happens before the upload. So the snapshot the
//! engine just took *is* the server's current copy, and comparing it to a digest
//! costs one hash of a file already on local disk. See
//! `queue::Op::Transfer::only_if_unchanged`, which carries the digest, and
//! `engine::run_job`, which enforces it.
//!
//! A refused save is a **give-up, not a retry**: retrying cannot make the
//! server's copy go back to what it was, so a job that kept trying would be a
//! loop that fails identically every time. The working copy is untouched and
//! still on disk, and the session says where.
//!
//! ## What does not survive a restart
//!
//! Sessions do not, and that is deliberate rather than unfinished. The queue
//! survives because a pending transfer is work with no other participant; an
//! edit session's other participant is an editor process this daemon did not
//! start and cannot see. A session restored after a restart would be watching a
//! file nobody has open, and its first act would be to notice a difference it
//! has no way to explain.
//!
//! A session nobody ends outlives the window that started it, which is the
//! design working rather than failing: the bar naming it comes back the next
//! time that host is connected to, so it is always findable and always
//! endable. What it costs in the meantime is one `stat` per [`INTERVAL`] and a
//! working copy on disk, and a daemon restart clears both — which is a better
//! trade than a timeout that would eventually discard something somebody typed.
//!
//! The **working copy is never deleted on the way out**, for the same reason
//! nothing else here is destroyed without being kept: after a restart we cannot
//! prove a file's contents reached the server, and a file we cannot prove is
//! safe is one we do not delete. Orphans are logged with their paths at startup.
//! [`Edits::end`] does delete one, and only when it can show the server has the
//! same bytes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// How often a working copy is looked at.
///
/// A second is under the threshold at which a person notices a delay in
/// something they did not ask to happen, and two of them — the stability rule
/// above means a save takes two polls — is still under the time an editor takes
/// to write and a server takes to answer. Shorter would buy nothing but wakeups.
pub const INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Where a session is in the loop.
///
/// Each variant is a thing the window has to draw differently, and nothing else
/// is a state: "the user is typing" is not one, because it is indistinguishable
/// from "the user has gone to lunch" and neither changes what we do next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Fetching the first copy. The editor must not be launched yet — opening
    /// an empty file and having it fill in underneath is how an editor's own
    /// "the file changed on disk" prompt gets fired on the first second.
    Fetching,
    /// The working copy is on disk. `note` can report a failed background
    /// check; saving still uses the engine's exact replacement precondition.
    Ready,
    /// A save is on the queue.
    Saving,
    /// The last save was refused because the server's copy is no longer the one
    /// that was fetched. The working copy is intact; nothing has been lost, and
    /// nothing further will be sent until the server version is opened anew.
    Stale,
    /// The last save failed for an ordinary reason — the connection, a
    /// permission — after the queue had finished retrying it.
    Failed,
}

/// What a working copy looked like when it was last examined.
///
/// The size and the mtime are the cheap half of the check and are never trusted
/// on their own: they decide whether to spend a hash, and the hash decides
/// everything else. A filesystem with a coarse mtime, or an editor that rewrites
/// a file to the same length within one clock tick, costs us a missed save if
/// the size and time are the whole story — so they are not.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    len: u64,
    modified: Option<SystemTime>,
    digest: String,
}

/// What is in flight for a session, if anything.
///
/// One at a time on purpose: a second save queued behind the first would be
/// racing it to the same path, and whichever landed second would win on
/// arrival order rather than on which the user meant.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InFlight {
    /// The first fetch. Carries the queue job so its outcome can be read.
    Fetching(u64),
    /// A save, and the digest it is carrying — which becomes the new agreed
    /// digest if and only if the job finishes.
    Saving { job: u64, digest: String },
}

impl InFlight {
    const fn job(&self) -> u64 {
        match self {
            InFlight::Fetching(job) | InFlight::Saving { job, .. } => *job,
        }
    }
}

/// One file open for editing.
#[derive(Debug, Clone)]
pub struct Session {
    pub id: u64,
    pub host: String,
    /// The file on the server, as the server names it.
    pub remote: String,
    /// The working copy, in this session's own directory. Its own directory so
    /// that the **basename survives**: an editor picks its syntax highlighting
    /// from the name, and a user checks the title bar to see which file they are
    /// in. A shared scratch directory would have to rename collisions away, and
    /// the file the user is looking at would stop being called what it is.
    pub working: PathBuf,
    pub phase: Phase,
    /// Conflict/failure details, or an unavailable background check while Ready.
    pub note: String,
    /// How many times this file has gone back to the server.
    pub saves: u32,
    /// Earlier working copies retained when opening the server version.
    pub kept: Vec<PathBuf>,
    /// The digest of the server's copy, as far as this session knows: what was
    /// fetched, or what was last successfully sent.
    agreed: String,
    seen: Option<Seen>,
    in_flight: Option<InFlight>,
    /// The working copy as it looked when a save was last given up on.
    ///
    /// **This is what stops a failed save becoming a loop**, and the loop it
    /// stops is a bad one: the engine gives up, the phase goes to `Failed`,
    /// nothing about the file has changed — so the next poll offers the same
    /// save again, with the same `expect`, which fails identically, and does so
    /// once per [`INTERVAL`] for ever. Each attempt is a *new* queue job, so the
    /// engine's own `MAX_ATTEMPTS` never applies across them and the persisted
    /// queue grows without bound. Exactly the shape of `docs/DEVELOPMENT.md`'s
    /// `set_state(Failed)` gotcha, relocated one process outwards.
    ///
    /// The whole [`Seen`] and not just the digest, deliberately: a person whose
    /// save failed because the connection was down retries by pressing Ctrl+S
    /// again, which writes the same bytes and moves the mtime. Comparing
    /// digests alone would refuse that — the one retry a user actually
    /// performs — while comparing the timestamp too lets it through and still
    /// blocks the case where nothing at all happened.
    refused: Option<Seen>,
    /// Nothing more will be sent from this session, whatever happens to the
    /// file.
    ///
    /// Set when the answer to "what does the server have" has stopped being
    /// knowable: its copy moved under us, or a save left the queue before its
    /// outcome was seen. Carrying on from either would mean comparing against a
    /// digest that is not what is over there — which produces the one message
    /// this feature must never get wrong, "somebody changed it while you were
    /// editing", about a change the user made themselves.
    blocked: bool,
}

impl Session {
    /// Recovery cannot race a transfer already on the queue.
    #[must_use]
    pub fn can_reload(&self) -> bool {
        self.in_flight.is_none() && matches!(self.phase, Phase::Stale | Phase::Failed)
    }

    /// The copy a save actually sends.
    ///
    /// A save uploads a snapshot of the working copy rather than the working
    /// copy itself, and it is worth being clear that this is not tidiness.
    ///
    /// Two things go wrong without it, and both are the kind that happen to
    /// somebody once and are never reproduced. A user pressing Ctrl+S twice in
    /// the second between a save being decided and the engine reading the file
    /// gets an upload of the *second* version recorded under the digest of the
    /// first — so the save after that compares against a digest the server never
    /// had, and reports the server as changed by somebody else when the somebody
    /// was them. And an editor writing in place while the engine is reading is
    /// an upload of half a file, which is the thing invariant 15 exists to stop.
    ///
    /// It also makes a retry mean what it says: the engine resumes from a byte
    /// offset, and resuming into a file that has been rewritten underneath
    /// splices two versions together.
    ///
    /// Inside the session's own directory, so [`Edits::end`] takes it away with
    /// everything else.
    #[must_use]
    pub fn outbound(&self) -> PathBuf {
        let name = self.working.file_name().map_or_else(
            || std::ffi::OsString::from("file"),
            std::ffi::OsStr::to_os_string,
        );
        self.working
            .parent()
            .map_or_else(|| PathBuf::from(".sending"), |p| p.join(".sending"))
            .join(name)
    }

    /// Whether the working copy holds something the server has not got.
    ///
    /// The question [`Edits::end`] asks before deleting anything, and the one a
    /// window asks to decide whether closing is safe. `None` for a session that
    /// has not finished its first fetch — there is nothing to compare yet, and
    /// answering "no" would be a claim rather than an absence.
    #[must_use]
    pub fn unsent(&self) -> Option<bool> {
        let seen = self.seen.as_ref()?;
        Some(self.blocked || seen.digest != self.agreed)
    }
}

/// Every open edit session.
///
/// Not persisted — see the module doc on what does not survive a restart.
#[derive(Debug, Default)]
pub struct Edits {
    next: u64,
    sessions: Vec<Session>,
}

/// What a poll decided one session needs.
///
/// Returned rather than done, so the deciding is a pure function of the state
/// and the filesystem and can be tested without a queue, a bus or a server —
/// the same split as every `*_view` module in the window (invariant 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do.
    Idle,
    /// Send the working copy back, refusing unless the server still has
    /// `expect`.
    Save { id: u64, expect: String },
}

impl Edits {
    /// Empty, with ids that will not collide with anything left in `root`.
    ///
    /// **Session ids name directories on disk, and the working copies in them
    /// are deliberately never deleted on the way out.** So an `Edits` that
    /// started counting at 1 every time the daemon restarted would, on the very
    /// next Ctrl+E, hand out an id whose directory already exists — and the
    /// first thing a new session does is download the server's copy over the
    /// file there. That file is the one thing this module promises never to
    /// destroy: work somebody typed which never reached the server, and which
    /// is *most* likely to exist precisely when the daemon was restarted
    /// because something had gone wrong.
    ///
    /// A missing or unreadable directory means no orphans, which is the same
    /// answer as an empty one and the right one for a first run.
    #[must_use]
    pub fn resuming(root: &Path) -> Edits {
        let highest = std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().to_string_lossy().parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        Edits {
            next: highest,
            sessions: Vec::new(),
        }
    }

    #[must_use]
    pub fn new() -> Edits {
        Edits::default()
    }

    #[must_use]
    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    #[must_use]
    pub fn get(&self, id: u64) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    /// The session already editing `remote` on `host`, if there is one.
    ///
    /// Looked up before every [`Edits::begin`], because two sessions on one file
    /// would be two working copies racing to the same path — and the one that
    /// landed second would win on arrival order rather than on which the user
    /// meant. Asking for a file already open is not an error: it is somebody
    /// pressing the same key twice, and the right answer is the session they
    /// already have.
    #[must_use]
    pub fn find(&self, host: &str, remote: &str) -> Option<&Session> {
        self.sessions
            .iter()
            .find(|s| s.host == host && s.remote == remote)
    }

    /// Open a session, returning it and the job that must fetch the first copy.
    ///
    /// The directory is created here rather than by the transfer, because the
    /// caller needs the path to hand back before any bytes have moved: the
    /// window shows what it is fetching, and a path that does not exist yet is
    /// still the path it will be.
    ///
    /// The third value is whether this is a *new* session. A caller uses it to
    /// decide whether to fetch: asking for a file that is already open must not
    /// queue a second download over the working copy the user is typing into.
    ///
    /// # Errors
    /// Whatever the filesystem said about making the directory.
    pub fn begin(
        &mut self,
        root: &Path,
        host: &str,
        remote: &str,
    ) -> std::io::Result<(u64, PathBuf, bool)> {
        if let Some(existing) = self.find(host, remote) {
            return Ok((existing.id, existing.working.clone(), false));
        }
        self.begin_fresh(root, host, remote)
    }

    fn begin_fresh(
        &mut self,
        root: &Path,
        host: &str,
        remote: &str,
    ) -> std::io::Result<(u64, PathBuf, bool)> {
        // Past anything already on disk, even if `resuming` was not used or a
        // directory appeared since. The cost of skipping an id is nothing; the
        // cost of reusing one is somebody's unsent work.
        let dir = loop {
            self.next += 1;
            let dir = root.join(self.next.to_string());
            if !dir.exists() {
                break dir;
            }
        };
        let id = self.next;
        std::fs::create_dir_all(&dir)?;
        let working = dir.join(leaf(remote));
        self.sessions.push(Session {
            id,
            host: host.to_owned(),
            remote: remote.to_owned(),
            working: working.clone(),
            phase: Phase::Fetching,
            note: String::new(),
            saves: 0,
            kept: Vec::new(),
            agreed: String::new(),
            seen: None,
            in_flight: None,
            refused: None,
            blocked: false,
        });
        Ok((id, working, true))
    }

    /// Fetch into a new session, leaving the old editor's path untouched and
    /// unwatched. Even a clean disk copy may have an unsaved editor buffer.
    /// Allocation happens before retiring the old session so a full disk leaves
    /// the existing recovery action usable.
    pub fn reload(&mut self, root: &Path, id: u64) -> std::io::Result<(u64, PathBuf)> {
        let old = self
            .get(id)
            .filter(|s| s.can_reload())
            .cloned()
            .ok_or_else(|| std::io::Error::other("this edit session is not awaiting recovery"))?;
        let (next, working, _) = self.begin_fresh(root, &old.host, &old.remote)?;
        let new = self.session_mut(next).expect("just created");
        new.kept = old.kept;
        // A previously opened editor may be between unlink and rename when
        // checked, or still hold a buffer it will save later. Keep naming its
        // path even when temporarily absent; an initial fetch that never
        // created a copy has no such editor and nothing to advertise as kept.
        if old.seen.is_some() || old.working.exists() {
            new.kept.push(old.working);
        }
        self.sessions.retain(|s| s.id != id);
        Ok((next, working))
    }

    /// A fetch could not even be queued. Keep the recovery action available.
    pub fn fetch_failed(&mut self, id: u64, reason: String) {
        if let Some(s) = self.session_mut(id) {
            s.phase = Phase::Failed;
            s.note = reason;
            s.blocked = true;
        }
    }

    /// Note the queue job that is fetching a session's first copy.
    pub fn fetching(&mut self, id: u64, job: u64) {
        if let Some(s) = self.session_mut(id) {
            s.in_flight = Some(InFlight::Fetching(job));
        }
    }

    /// Note the queue job that is carrying a save.
    pub fn saving(&mut self, id: u64, job: u64, digest: String) {
        if let Some(s) = self.session_mut(id) {
            s.in_flight = Some(InFlight::Saving { job, digest });
            s.phase = Phase::Saving;
            s.note.clear();
        }
    }

    /// Whether this session will still act on a change to the working copy.
    ///
    /// Two things stop it, and they are different: [`Session::blocked`] stops
    /// it for good, and [`Session::refused`] stops it only until the file moves
    /// again — which is what makes a failed save retryable by the gesture a
    /// person actually makes, and a failed save that nobody touches not a loop.
    fn watching(session: &Session, now: Option<&Seen>) -> bool {
        if session.blocked {
            return false;
        }
        match (&session.refused, now) {
            (Some(refused), Some(now)) => refused != now,
            _ => true,
        }
    }

    /// End a session, and say whether the working copy was deleted.
    ///
    /// Deleted only when the server demonstrably has the same bytes. Anything
    /// else — unsent edits, a fetch that never finished, a save that was refused
    /// — keeps the file and returns its path, because a working copy is
    /// something a person typed and this daemon does not destroy those to tidy
    /// up. The caller says where it is; silently keeping it would be a leak, and
    /// silently deleting it would be the thing this whole crate is written to
    /// avoid.
    pub fn end(&mut self, id: u64) -> Option<Ended> {
        let i = self.sessions.iter().position(|s| s.id == id)?;
        let session = self.sessions.remove(i);
        let keep = match session.unsent() {
            // The last look said the server has these bytes. Looked at again
            // now: that look is up to a poll interval old, and a save made in
            // between (save, then Stop editing) was deleted with the directory
            // while being neither here nor on the server. Kept unless the file
            // on disk still hashes to what the server holds; a file that cannot
            // be read is kept too.
            Some(false) => {
                crate::edit::digest_of(&session.working).as_deref() != Some(session.agreed.as_str())
            }
            // Something was typed that it has not got.
            Some(true) => true,
            // The first fetch never landed, so there is nothing to compare —
            // and usually nothing on disk either. Asked of the filesystem rather
            // than assumed: `Kept` for a path that was never written names a
            // file that is not there, which is a worse answer than either of
            // the two real ones, and it leaves an empty directory behind for
            // the next startup to report as an orphan.
            None => session.working.exists(),
        };
        if keep {
            return Some(Ended::Kept {
                working: session.working,
            });
        }
        // The whole directory, not just the file: it is this session's and
        // nothing else's, and an editor may have left a swap file beside it.
        let dir = session
            .working
            .parent()
            .map_or_else(|| session.working.clone(), Path::to_path_buf);
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            tracing::warn!(dir = %dir.display(), "could not remove the working copy: {e}");
            return Some(Ended::Kept {
                working: session.working,
            });
        }
        Some(Ended::Removed)
    }

    /// What became of a session's working copy.
    fn session_mut(&mut self, id: u64) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    /// Look at every session once and say what each needs.
    ///
    /// `outcome` answers "what happened to queue job N", which is how the
    /// filesystem half of this stays free of the queue: a caller that has the
    /// queue lock resolves the jobs, and the deciding here is a function of
    /// values. `None` means the job is still going.
    pub fn poll(
        &mut self,
        outcome: &HashMap<u64, Outcome>,
        now: impl Fn(&Path) -> Option<(u64, Option<SystemTime>)>,
        digest: impl Fn(&Path) -> Option<String>,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        for session in &mut self.sessions {
            steps.push(step(session, outcome, &now, &digest));
        }
        steps.retain(|s| *s != Step::Idle);
        steps
    }
}

/// Delay between background checks; independent of the local save poll.
pub const REMOTE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
pub const REMOTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// A background check must not quietly download an arbitrarily large file.
pub const REMOTE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Captures the agreement and save generation, so a late observation cannot
/// accuse our own upload of being somebody else's change (including an ABA
/// sequence where two saves bring the digest back to its starting value).
#[derive(Debug, Clone)]
struct RemoteCheck {
    id: u64,
    saves: u32,
    agreed: String,
    host: String,
    remote: String,
}

impl Edits {
    fn remote_checks(&self) -> Vec<RemoteCheck> {
        self.sessions
            .iter()
            .filter(|s| {
                !s.blocked
                    && s.in_flight.is_none()
                    && !s.agreed.is_empty()
                    && s.phase == Phase::Ready
            })
            .map(|s| RemoteCheck {
                id: s.id,
                saves: s.saves,
                agreed: s.agreed.clone(),
                host: s.host.clone(),
                remote: s.remote.clone(),
            })
            .collect()
    }

    fn remote_checked(
        &mut self,
        check: &RemoteCheck,
        result: Result<Option<String>, String>,
    ) -> bool {
        let Some(s) = self.session_mut(check.id) else {
            return false;
        };
        if s.blocked
            || s.in_flight.is_some()
            || s.saves != check.saves
            || s.agreed != check.agreed
            || s.phase != Phase::Ready
        {
            return false;
        }
        let before = s.note.clone();
        match result {
            Ok(Some(digest)) if digest == s.agreed => s.note.clear(),
            Ok(_) => {
                s.phase = Phase::Stale;
                s.blocked = true;
                s.note = format!("{} {STALE_MARKER} while you were editing. Nothing in your working copy has been touched", leaf(&s.remote));
            }
            Err(reason) => {
                s.note = format!("Could not check the server copy: {reason}. Saving still checks before replacing it");
            }
        }
        before != s.note
    }
}

pub struct RemoteDeps {
    pub edits: std::sync::Arc<tokio::sync::Mutex<Edits>>,
    pub announce: std::sync::Arc<tokio::sync::Notify>,
    pub access: crate::remote_access::Access,
    pub interval: std::time::Duration,
    pub timeout: std::time::Duration,
}

/// Check one file at a time without queue rows or locks held over network I/O.
/// Local saves continue while the network is slow. Every result is conditional
/// on the exact agreement which started it; reload/end simply retire that id.
pub async fn run_remote(deps: RemoteDeps) {
    let mut ticker = tokio::time::interval(deps.interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let checks = deps.edits.lock().await.remote_checks();
        for check in checks {
            let result = tokio::time::timeout(deps.timeout, check_remote(&deps.access, &check))
                .await
                .unwrap_or_else(|_| Err("the server did not answer in time".to_owned()));
            if deps.edits.lock().await.remote_checked(&check, result) {
                deps.announce.notify_one();
            }
        }
    }
}

async fn check_remote(
    access: &crate::remote_access::Access,
    check: &RemoteCheck,
) -> Result<Option<String>, String> {
    let mut transport = access.open(&check.host).await?;
    let result = observe_remote(transport.as_mut(), &check.remote).await;
    // A close error cannot turn a verified mismatch into an unknown result.
    let _ = transport.close().await;
    result
}

async fn observe_remote(
    transport: &mut dyn owlery_transport::Transport,
    remote: &str,
) -> Result<Option<String>, String> {
    // Reading a known file need not require permission to list its directory.
    // The successful path therefore stats just that file, even in a directory
    // containing millions of unrelated names.
    let len = match transport.size_of(remote).await {
        Ok(len) => len,
        Err(e) => return classify_missing(transport, remote, e).await,
    };
    if len > REMOTE_MAX_BYTES {
        return Err("background checks are limited to files up to 16 MiB".to_owned());
    }
    match crate::transfer_check::digest_remote(transport, remote, len, &mut |_| {
        std::ops::ControlFlow::Continue(())
    })
    .await
    {
        Ok((digest, _)) => Ok(Some(digest)),
        Err(e) => classify_missing(transport, remote, e).await,
    }
}

/// The transport does not expose a typed not-found stat error. Only a
/// successful listing can distinguish a removed/replaced file from an
/// unavailable server or permission failure; never guess from error text.
async fn classify_missing(
    transport: &mut dyn owlery_transport::Transport,
    remote: &str,
    error: owlery_transport::TransportError,
) -> Result<Option<String>, String> {
    let path = Path::new(remote);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Ok(entries) = transport.list_dir(&parent.to_string_lossy()).await {
        if entries
            .iter()
            .find(|e| e.name == leaf(remote))
            .is_none_or(|e| e.is_dir)
        {
            return Ok(None);
        }
    }
    Err(owlery_transport::describe(&error))
}

/// What became of a working copy when its session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// Gone: the server has the same bytes.
    Removed,
    /// Left where it is, because it holds something the server has not got — or
    /// because we could not show that it does not.
    Kept { working: PathBuf },
}

/// What the queue says became of a job an edit session was waiting on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// Finished failing — the queue has given up. Carries the sentence to show.
    GaveUp(String),
    /// The job left the queue before anything saw it finish, so whether it
    /// worked is not knowable.
    ///
    /// Its own outcome and not a kind of `GaveUp`, because the two differ in
    /// exactly the way that matters: after a failure the server still has what
    /// it had, and after this we do not know what it has. Reading it as a
    /// failure — which is what "job vanished, call it given up" amounts to —
    /// leaves `agreed` pointing at a version that may already have been
    /// replaced, and the *next* save then accuses somebody of changing the file
    /// while the user was editing. That somebody is the user.
    Unknown,
}

/// Advance one session. See [`Edits::poll`].
fn step(
    session: &mut Session,
    outcome: &HashMap<u64, Outcome>,
    now: &impl Fn(&Path) -> Option<(u64, Option<SystemTime>)>,
    digest: &impl Fn(&Path) -> Option<String>,
) -> Step {
    // Resolve what is in flight first. Until that is settled there is nothing
    // useful to say about the file on disk: during a save the working copy is
    // *expected* to differ from the agreed digest, and acting on that would
    // queue a second copy of the save already going.
    if let Some(flight) = &session.in_flight {
        match outcome.get(&flight.job()) {
            None => return Step::Idle,
            Some(Outcome::Done) => match flight {
                InFlight::Fetching(_) => {
                    session.in_flight = None;
                    // Read the fetched file to learn what the server had. Not
                    // taken from the transfer's own bytes: the file on disk is
                    // what the editor is about to open, and the digest has to be
                    // of that, or the first save would compare the user's edit
                    // against something they never saw.
                    match digest(&session.working) {
                        Some(d) => {
                            session.agreed = d.clone();
                            session.seen = look(&session.working, now, Some(d));
                            session.phase = Phase::Ready;
                        }
                        None => {
                            session.phase = Phase::Failed;
                            session.note =
                                "the file was fetched but could not be read back".to_owned();
                        }
                    }
                    return Step::Idle;
                }
                InFlight::Saving { digest: sent, .. } => {
                    // The server now has what we sent, so that is the new
                    // agreement. Set before anything else looks at the file, or
                    // the very next poll reads its own save as a change.
                    session.agreed = sent.clone();
                    session.saves += 1;
                    session.phase = Phase::Ready;
                    session.note.clear();
                    session.in_flight = None;
                    session.refused = None;
                }
            },
            Some(Outcome::GaveUp(reason)) => {
                let fetching = matches!(flight, InFlight::Fetching(_));
                session.in_flight = None;
                session.note = reason.clone();
                // Whatever the reason, these exact bytes are not offered again
                // until the file moves. Without this the next poll queues the
                // same save, which fails identically, once a second, for ever —
                // and each attempt is a fresh queue job, so the engine's own
                // retry limit never applies across them.
                session.refused = session.seen.clone();
                // A refused precondition is not an ordinary failure and must not
                // read like one: nothing is wrong with the connection, the
                // server, or the file, and trying again would do the same thing.
                // It also means the agreed digest is now known to be wrong, so
                // nothing further can be compared against it.
                if !fetching && reason.contains(STALE_MARKER) {
                    session.phase = Phase::Stale;
                    session.blocked = true;
                } else {
                    session.phase = Phase::Failed;
                }
                return Step::Idle;
            }
            Some(Outcome::Unknown) => {
                session.in_flight = None;
                session.phase = Phase::Failed;
                session.blocked = true;
                session.note = format!(
                    "the transfer of {} left the queue before Owlery saw it finish, so what \
                     the server has now is not known — stop editing and start again to be \
                     sure. Nothing in the working copy has been touched",
                    leaf(&session.remote)
                );
                return Step::Idle;
            }
        }
    }

    if session.blocked {
        return Step::Idle;
    }
    // Nothing to compare against yet: the first fetch has not landed, so the
    // file on disk is a partial download or is not there at all.
    if session.agreed.is_empty() {
        return Step::Idle;
    }

    let Some((len, modified)) = now(&session.working) else {
        // The working copy has gone. Not an error to report and not a save to
        // send: an editor that writes by rename has a window in which the target
        // does not exist, and a session whose file a user deleted has nothing to
        // send either. The next poll finds it or does not.
        return Step::Idle;
    };
    let cheap_match = session
        .seen
        .as_ref()
        .is_some_and(|s| s.len == len && s.modified == modified);
    if cheap_match {
        // Stable *and* already examined. This is the steady state — an editor
        // open with nothing being typed — and it costs one stat.
        let seen = session.seen.as_ref().expect("matched above");
        if seen.digest == session.agreed {
            return Step::Idle;
        }
        // Refused before, and nothing has moved since. Offering it again would
        // be the loop this exists to stop.
        if !Edits::watching(session, Some(seen)) {
            return Step::Idle;
        }
        return Step::Save {
            id: session.id,
            expect: session.agreed.clone(),
        };
    }

    // Size or time moved. Hash it, and record — but do not act this time round.
    // A save is sent only once the same bytes have been seen twice, because an
    // editor writing in place is not atomic and the half of a file that happened
    // to be written when we looked is not a file (invariant 15).
    session.seen = look(&session.working, now, digest(&session.working));
    Step::Idle
}

/// The marker a refused-precondition failure carries, so that a reason coming
/// back off the queue as a string can still be told from an ordinary one.
///
/// A string rather than a typed error because that is what the queue carries and
/// what the bus carries; the alternative is a second channel saying the same
/// thing about the same job, which is a second channel that can disagree. It is
/// a phrase and not a code so that the sentence a user reads and the sentence
/// this matches on are the same sentence — one of them going stale is then not
/// possible.
pub const STALE_MARKER: &str = "changed on the server";

/// Stat a path and pair it with a digest, when there is one.
fn look(
    path: &Path,
    now: &impl Fn(&Path) -> Option<(u64, Option<SystemTime>)>,
    digest: Option<String>,
) -> Option<Seen> {
    let (len, modified) = now(path)?;
    Some(Seen {
        len,
        modified,
        digest: digest?,
    })
}

/// The last segment of a remote path.
///
/// Falls back to a name rather than an empty one: a path ending in a slash is
/// not a file we would be editing, but a working copy with no name at all is a
/// path that cannot be opened, and failing later is worse than failing oddly.
#[must_use]
pub fn leaf(remote: &str) -> String {
    let trimmed = remote.trim_end_matches('/');
    match trimmed.rsplit('/').next() {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => "file".to_owned(),
    }
}

/// Size and modification time, for the cheap half of the check.
#[must_use]
pub fn stat(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

/// SHA-256 of a file, hex-encoded.
///
/// SHA-256 because `sha2` is already here for `known_hosts` fingerprints, so
/// this adds no dependency, and because the comparison is against a copy of the
/// same file fetched from a server — a cryptographic hash is not needed for
/// collisions nobody is constructing, but it is what is already in the build,
/// and a weaker one would be a choice to defend rather than a default.
#[must_use]
pub fn digest_of(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Where working copies live: `$XDG_STATE_HOME/owlery/edit`.
///
/// The state directory rather than `$XDG_RUNTIME_DIR`, which would be the
/// obvious home for a scratch file. Runtime is tmpfs and is cleared at logout,
/// and a queue that survives a restart holding a job whose source is a file that
/// did not is a queue that fails on resume — for the one job that is carrying
/// something the user typed.
///
/// # Errors
/// Whatever [`crate::service::state_dir`] said.
pub fn edit_dir() -> anyhow::Result<PathBuf> {
    Ok(crate::service::state_dir()?.join("edit"))
}

/// Say where any working copies left by a previous run are.
///
/// Not deleted: after a restart there is no way to show that a file's contents
/// reached the server, and a file we cannot prove is safe is one we do not
/// remove. Logged so the disk they are on is not a mystery.
pub fn report_orphans(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let orphans: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    if orphans.is_empty() {
        return;
    }
    tracing::info!(
        count = orphans.len(),
        "working copies from a previous run are still here; \
         edit sessions do not survive a restart, and these are not deleted \
         because there is no way now to show the server has them"
    );
    for dir in orphans {
        tracing::info!(path = %dir.display(), "left from an earlier edit session");
    }
}

/// What [`run`] needs. A struct rather than six arguments, for the same reason
/// `engine::Deps` is one: a call with six `Arc`s in it is a call whose arguments
/// can be swapped without the compiler noticing.
pub struct Deps {
    pub edits: std::sync::Arc<tokio::sync::Mutex<Edits>>,
    pub queue: std::sync::Arc<tokio::sync::Mutex<crate::queue::Queue>>,
    pub queue_path: PathBuf,
    /// Nudges the engine when a save lands on the queue.
    pub wake: std::sync::Arc<tokio::sync::Notify>,
    /// Turns into `QueueChanged`.
    pub queue_announce: std::sync::Arc<tokio::sync::Notify>,
    /// Turns into `EditsChanged`.
    pub announce: std::sync::Arc<tokio::sync::Notify>,
}

/// The loop that turns a working copy changing into a save on the queue.
///
/// Everything it decides is decided by [`Edits::poll`], which is a function of
/// values; this is the part that has a clock, a filesystem and a queue. Split
/// that way for the same reason every `*_view` module in the window is split
/// from its widgets (invariant 3): the interesting cases are an editor writing
/// half a file, a save landing, and a server moving underneath, and none of
/// those should need a server to test.
///
/// Runs for the life of the daemon. It costs one wakeup per [`INTERVAL`] with no
/// sessions open, which is the price of not needing to be started and stopped —
/// and a loop that is sometimes not running is one that is sometimes not
/// watching the file somebody is typing into.
pub async fn run(deps: Deps) {
    let Deps {
        edits,
        queue,
        queue_path,
        wake,
        queue_announce,
        announce,
    } = deps;
    let writer = crate::service::QueueWriter::new(
        std::sync::Arc::clone(&queue),
        queue_path,
        wake,
        queue_announce,
    );
    let mut ticker = tokio::time::interval(INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let steps = {
            let mut edits = edits.lock().await;
            if edits.sessions().is_empty() {
                continue;
            }
            let before = summary(&edits);
            // The lock order is edits then queue, everywhere, so that this and
            // `EditService` cannot deadlock against each other.
            let outcomes = {
                let q = queue.lock().await;
                outcomes_of(&edits, &q)
            };
            // `spawn_blocking` is not used for the hashing, and the reason is
            // the two-stage check: in the steady state a poll is one `stat` per
            // session, and a hash happens only in the tick after a file was
            // written — which is a file an editor has just finished writing and
            // is therefore in the page cache. Sending a whole tokio worker to
            // sleep for that is a worse trade than the microseconds it costs.
            let steps = edits.poll(&outcomes, stat, digest_of);
            if summary(&edits) != before {
                announce.notify_one();
            }
            steps
        };

        for step in steps {
            let Step::Save { id, expect } = step else {
                continue;
            };
            // Keep the edit lock through enqueueing (edits, then queue).
            // Re-reading alone leaves a gap: Reload could retire this path
            // while it is being staged, and an upload would still be queued
            // from the editor we just promised to stop watching. End has the
            // same race. A recovery now either precedes this whole save or sees
            // it in flight and refuses until its outcome is known.
            let mut edits = edits.lock().await;
            let Some(session) = edits.get(id) else {
                continue;
            };
            if session.blocked || session.in_flight.is_some() || session.agreed != expect {
                continue;
            }
            let (host, working, outbound, remote) = (
                session.host.clone(),
                session.working.clone(),
                session.outbound(),
                session.remote.clone(),
            );

            // Take the copy first and hash *it*. See `Session::outbound` for
            // what goes wrong when the thing hashed and the thing uploaded are
            // not the same bytes.
            let staged = outbound
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::copy(&working, &outbound))
                .map_err(|e| e.to_string())
                .and_then(|_| {
                    digest_of(&outbound).ok_or_else(|| "the copy could not be read".to_owned())
                });
            let sending = match staged {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(id, "could not stage a save: {e}");
                    continue;
                }
            };

            match writer
                .enqueue(
                    crate::queue::Op::Transfer {
                        direction: crate::queue::Direction::Upload,
                        and_remove_source: false,
                        only_if_unchanged: Some(expect),
                    },
                    &host,
                    outbound,
                    &remote,
                )
                .await
            {
                Ok(queued) => {
                    edits.saving(id, queued, sending);
                    announce.notify_one();
                    tracing::info!(id, job = queued, remote = %remote, "saving an edited file");
                }
                Err(e) => tracing::warn!(id, "could not queue a save: {e}"),
            }
        }
    }
}

/// What the queue says became of every job an edit session is waiting on.
///
/// A job that has left the queue counts as given up, not as still going: the
/// user cancelled it or cleared the finished rows, and a session waiting for ever
/// on a job nobody can see is a session that silently stops saving.
fn outcomes_of(edits: &Edits, queue: &crate::queue::Queue) -> HashMap<u64, Outcome> {
    use crate::queue::JobState;
    let mut out = HashMap::new();
    for session in edits.sessions() {
        let Some(job) = session.in_flight.as_ref().map(InFlight::job) else {
            continue;
        };
        let outcome = match queue.get(job) {
            None => Outcome::Unknown,
            Some(j) => match &j.state {
                JobState::Done => Outcome::Done,
                // Between backoffs is not an outcome. `will_be_retried` is the
                // daemon's own rule about that and is asked rather than
                // recomputed, so what the engine does next and what a session
                // believes are the same decision.
                JobState::Failed { reason } if !j.will_be_retried() => {
                    Outcome::GaveUp(reason.clone())
                }
                _ => continue,
            },
        };
        out.insert(job, outcome);
    }
    out
}

/// A cheap fingerprint of what a client would see, so a tick that changed
/// nothing does not emit a signal.
///
/// Without it the daemon would emit `EditsChanged` once a second for ever, and a
/// signal that always fires carries no information — clients would either
/// re-read the list every second or learn to ignore it.
fn summary(edits: &Edits) -> Vec<(u64, Phase, u32, bool)> {
    edits
        .sessions()
        .iter()
        .map(|s| (s.id, s.phase.clone(), s.saves, s.unsent().unwrap_or(false)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A filesystem that answers from a map, so the interesting cases are values
    /// rather than files: an editor writing half a file, a save landing, a
    /// server changing underneath.
    #[derive(Default, Clone)]
    struct Fake {
        content: std::cell::RefCell<HashMap<PathBuf, (Vec<u8>, u64)>>,
    }

    impl Fake {
        fn write(&self, path: &Path, body: &str) {
            let mut c = self.content.borrow_mut();
            let tick = c.get(path).map_or(0, |(_, t)| t + 1);
            c.insert(path.to_owned(), (body.as_bytes().to_vec(), tick));
        }
        fn stat(&self) -> impl Fn(&Path) -> Option<(u64, Option<SystemTime>)> + '_ {
            move |p| {
                let c = self.content.borrow();
                let (body, tick) = c.get(p)?;
                Some((
                    body.len() as u64,
                    Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(*tick)),
                ))
            }
        }
        fn digest(&self) -> impl Fn(&Path) -> Option<String> + '_ {
            move |p| {
                let c = self.content.borrow();
                let (body, _) = c.get(p)?;
                let mut h = Sha256::new();
                h.update(body);
                Some(hex(&h.finalize()))
            }
        }
    }

    /// Open a session that has finished its first fetch, holding `body`.
    fn opened(edits: &mut Edits, fs: &Fake, root: &Path, body: &str) -> u64 {
        let (id, working, _) = edits.begin(root, "prod", "/srv/app.conf").expect("begin");
        edits.fetching(id, 7);
        fs.write(&working, body);
        let done = HashMap::from([(7, Outcome::Done)]);
        edits.poll(&done, fs.stat(), fs.digest());
        id
    }

    /// A temp root of this test's own, removed when the test ends — pass or
    /// fail. It used to be a plain directory named by pid that most tests
    /// never removed, so every gate run left another set of them in /tmp.
    ///
    /// Per test, not shared: session ids start at 1 in every fresh `Edits`, so
    /// two tests sharing a root are two tests using `<root>/1` — and they run in
    /// parallel. The same trap as the rig tests that write into the sandbox
    /// root, one crate over.
    struct Root(tempfile::TempDir);
    impl std::ops::Deref for Root {
        type Target = Path;
        fn deref(&self) -> &Path {
            self.0.path()
        }
    }
    impl AsRef<Path> for Root {
        fn as_ref(&self) -> &Path {
            self.0.path()
        }
    }
    fn root(who: &str) -> Root {
        Root(
            tempfile::Builder::new()
                .prefix(&format!("owlery-edit-{who}-"))
                .tempdir()
                .expect("temp root"),
        )
    }

    #[test]
    fn recovery_keeps_old_editor_paths_and_watches_only_the_new_copy() {
        let root = root("recovery_keeps_old_editor_paths");
        let mut edits = Edits::new();
        let (id, old, _) = edits.begin(&root, "prod", "/srv/file.conf").unwrap();
        std::fs::write(&old, "my unsent work").unwrap();
        edits.fetch_failed(id, "refused".into());
        let (next, working) = edits.reload(&root, id).unwrap();
        assert_ne!(id, next);
        assert_ne!(old, working);
        assert_eq!(working.file_name(), old.file_name());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "my unsent work");
        assert!(edits.get(id).is_none());
        assert_eq!(edits.get(next).unwrap().kept, vec![old.clone()]);
        edits.fetching(next, 10);
        std::fs::write(&working, "the server version").unwrap();
        edits.poll(&HashMap::from([(10, Outcome::Done)]), stat, digest_of);
        // The old editor still has its buffer. Saving it now must not upload.
        std::fs::write(&old, "saved later from the old buffer").unwrap();
        for _ in 0..3 {
            assert!(edits.poll(&HashMap::new(), stat, digest_of).is_empty());
        }
        assert_eq!(edits.end(next), Some(Ended::Removed));
        assert_eq!(
            std::fs::read_to_string(&old).unwrap(),
            "saved later from the old buffer"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_refuses_active_sessions_and_a_second_request_for_the_old_id() {
        let root = root("recovery_refuses_active_sessions");
        let mut edits = Edits::new();
        let (id, _, _) = edits.begin(&root, "prod", "/srv/file").unwrap();
        assert!(edits.reload(&root, id).is_err(), "still fetching");
        edits.fetch_failed(id, "offline".into());
        let (next, _) = edits.reload(&root, id).unwrap();
        assert!(
            edits.reload(&root, id).is_err(),
            "double click cannot start two downloads"
        );
        let s = edits.session_mut(next).unwrap();
        s.phase = Phase::Ready;
        assert!(edits.reload(&root, next).is_err());
        edits.saving(next, 1, "digest".into());
        assert!(edits.reload(&root, next).is_err());
        assert_eq!(edits.sessions().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_recovery_allocation_keeps_the_original_session_available() {
        let root = root("a_failed_recovery_allocation");
        let mut edits = Edits::new();
        let (id, old, _) = edits.begin(&root, "prod", "/srv/file").unwrap();
        std::fs::write(&old, "unsent").unwrap();
        edits.fetch_failed(id, "offline".into());
        assert!(
            edits.reload(&old, id).is_err(),
            "a file cannot hold a directory"
        );
        assert!(edits.get(id).unwrap().can_reload());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "unsent");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn repeated_recovery_keeps_every_earlier_path() {
        let root = root("repeated_recovery");
        let mut edits = Edits::new();
        let (first, old, _) = edits.begin(&root, "prod", "/srv/file").unwrap();
        std::fs::write(&old, "first version").unwrap();
        edits.fetch_failed(first, "offline".into());
        let (next, working) = edits.reload(&root, first).unwrap();
        std::fs::write(&working, "second version").unwrap();
        edits.fetch_failed(next, "offline again".into());
        let (last, _) = edits.reload(&root, next).unwrap();
        assert_eq!(edits.get(last).unwrap().kept, vec![old, working]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn idle_mismatch_blocks_saves_and_keeps_even_a_clean_disk_copy() {
        let fs = Fake::default();
        let mut edits = Edits::new();
        let root = root("idle_mismatch_keeps_clean_copy");
        let id = opened(&mut edits, &fs, &root, "hello");
        let working = edits.get(id).unwrap().working.clone();
        std::fs::write(&working, "hello").unwrap();
        let check = edits.remote_checks().remove(0);
        assert!(edits.remote_checked(&check, Ok(Some("different".into()))));
        assert_eq!(edits.get(id).unwrap().phase, Phase::Stale);
        assert!(edits.get(id).unwrap().can_reload());
        fs.write(&working, "saved after notification");
        for _ in 0..4 {
            assert!(edits
                .poll(&HashMap::new(), fs.stat(), fs.digest())
                .is_empty());
            assert!(edits.remote_checks().is_empty());
        }
        assert!(matches!(edits.end(id), Some(Ended::Kept { .. })));
        assert_eq!(std::fs::read_to_string(&working).unwrap(), "hello");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn idle_failures_are_visible_recoverable_and_not_a_conflict() {
        let scratch = root("idle_network_failure");
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello");
        let check = edits.remote_checks().remove(0);
        assert!(edits.remote_checked(&check, Err("offline".into())));
        let s = edits.get(id).unwrap();
        assert_eq!(s.phase, Phase::Ready);
        assert!(s.note.contains("offline"));
        assert!(!s.note.contains(STALE_MARKER));
        assert!(
            !edits.remote_checked(&check, Err("offline".into())),
            "no repeated notification"
        );
        assert!(edits.remote_checked(&check, Ok(Some(check.agreed.clone()))));
        assert!(edits.get(id).unwrap().note.is_empty());
    }

    #[test]
    fn an_idle_check_cannot_race_a_save_or_its_completed_generation() {
        let scratch = root("idle_save_race");
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello");
        let check = edits.remote_checks().remove(0);
        edits.saving(id, 91, check.agreed.clone());
        assert!(!edits.remote_checked(&check, Ok(None)));
        assert!(edits.remote_checks().is_empty());
        edits.poll(
            &HashMap::from([(91, Outcome::Done)]),
            fs.stat(),
            fs.digest(),
        );
        assert!(
            !edits.remote_checked(&check, Ok(None)),
            "same digest but later generation"
        );
        assert_eq!(edits.get(id).unwrap().phase, Phase::Ready);
    }

    #[test]
    fn a_late_check_cannot_touch_a_reloaded_editor() {
        let fs = Fake::default();
        let mut edits = Edits::new();
        let root = root("idle_reload_race");
        let id = opened(&mut edits, &fs, &root, "hello");
        let check = edits.remote_checks().remove(0);
        assert!(
            edits.remote_checked(&check, Ok(None)),
            "confirmed deletion is stale"
        );
        let (new, _) = edits.reload(&root, id).unwrap();
        assert!(!edits.remote_checked(&check, Ok(Some(check.agreed.clone()))));
        assert_eq!(edits.get(new).unwrap().phase, Phase::Fetching);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_fetched_file_is_ready_and_has_nothing_to_send() {
        let scratch = root("a_fetched_file_is_ready_and_has_nothing_to_send");
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello\n");
        let session = edits.get(id).expect("session");
        assert_eq!(session.phase, Phase::Ready);
        assert_eq!(session.unsent(), Some(false));
        assert_eq!(session.saves, 0);
    }

    #[test]
    fn the_working_copy_keeps_the_file_s_own_name() {
        let scratch = root("the_working_copy_keeps_the_file_s_own_name");
        // An editor picks its syntax highlighting from the name, and a person
        // checks the title bar to see which file they are in.
        let mut edits = Edits::new();
        let (_, working, _) = edits
            .begin(&scratch, "prod", "/srv/www/index.html")
            .expect("begin");
        assert_eq!(working.file_name().unwrap(), "index.html");
        assert_eq!(leaf("/srv/x/"), "x");
        assert_eq!(leaf("/"), "file", "a name that cannot be opened is worse");
    }

    #[test]
    fn a_save_waits_for_the_file_to_stop_moving() {
        let scratch = root("a_save_waits_for_the_file_to_stop_moving");
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello\n");
        let working = edits.get(id).expect("session").working.clone();
        let quiet = HashMap::new();

        // An editor writing in place: the first half of the file is on disk.
        fs.write(&working, "hel");
        assert_eq!(
            edits.poll(&quiet, fs.stat(), fs.digest()),
            Vec::new(),
            "half a file is not a file — invariant 15 is not weaker here"
        );
        // Still writing.
        fs.write(&working, "hello, world\n");
        assert_eq!(edits.poll(&quiet, fs.stat(), fs.digest()), Vec::new());
        // Now it has stopped.
        assert_eq!(
            edits.poll(&quiet, fs.stat(), fs.digest()),
            vec![Step::Save {
                id,
                expect: edits.get(id).unwrap().agreed.clone()
            }]
        );
    }

    #[test]
    fn a_save_that_lands_becomes_the_new_agreement() {
        let scratch = root("a_save_that_lands_becomes_the_new_agreement");
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello\n");
        let working = edits.get(id).expect("session").working.clone();
        let quiet = HashMap::new();

        fs.write(&working, "edited\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        let steps = edits.poll(&quiet, fs.stat(), fs.digest());
        let Step::Save { expect, .. } = &steps[0] else {
            panic!("expected a save: {steps:?}");
        };
        assert_ne!(
            expect, "",
            "a save carries what the server is expected to hold"
        );

        let sent = fs.digest()(&working).expect("digest");
        edits.saving(id, 42, sent.clone());
        assert_eq!(edits.get(id).unwrap().phase, Phase::Saving);
        // While it is in flight the working copy differs from the agreed digest,
        // and that must not queue a second copy of the save already going.
        assert_eq!(edits.poll(&quiet, fs.stat(), fs.digest()), Vec::new());

        let done = HashMap::from([(42, Outcome::Done)]);
        assert_eq!(edits.poll(&done, fs.stat(), fs.digest()), Vec::new());
        let session = edits.get(id).expect("session");
        assert_eq!(session.phase, Phase::Ready);
        assert_eq!(session.saves, 1);
        assert_eq!(session.agreed, sent);
        // And the very next poll does not read our own save as a change.
        assert_eq!(edits.poll(&quiet, fs.stat(), fs.digest()), Vec::new());
        assert_eq!(edits.get(id).unwrap().unsent(), Some(false));
    }

    #[test]
    fn a_refused_save_stops_the_session_rather_than_asking_again() {
        let scratch = root("a_refused_save_stops_the_session_rather_than_asking_again");
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello\n");
        let working = edits.get(id).expect("session").working.clone();
        let quiet = HashMap::new();

        fs.write(&working, "mine\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        edits.poll(&quiet, fs.stat(), fs.digest());
        edits.saving(id, 9, fs.digest()(&working).expect("digest"));

        let refused = HashMap::from([(
            9,
            Outcome::GaveUp(format!("app.conf {STALE_MARKER} while you were editing")),
        )]);
        assert_eq!(edits.poll(&refused, fs.stat(), fs.digest()), Vec::new());
        {
            let session = edits.get(id).expect("session");
            assert_eq!(session.phase, Phase::Stale);
            assert!(session.note.contains(STALE_MARKER));
        }
        // And it does not keep offering the same save, which would fail
        // identically every time: the digest it would check against is known to
        // be wrong.
        assert_eq!(
            edits.poll(&quiet, fs.stat(), fs.digest()),
            Vec::new(),
            "retrying cannot make the server's copy go back to what it was"
        );
        assert_eq!(edits.get(id).unwrap().unsent(), Some(true));
    }

    #[test]
    fn a_failed_save_is_not_offered_again_until_the_file_moves() {
        let scratch = root("a_failed_save_is_not_offered_again");
        // The loop this stops: the engine gives up, the phase goes to `Failed`,
        // nothing about the file has changed — so the next poll offers the same
        // save, which fails identically, once a second for ever. Each attempt
        // is a *new* queue job, so the engine's own retry limit never applies
        // across them and the persisted queue grows without bound.
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello\n");
        let working = edits.get(id).expect("session").working.clone();
        let quiet = HashMap::new();

        fs.write(&working, "edited\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        edits.poll(&quiet, fs.stat(), fs.digest());
        edits.saving(id, 5, fs.digest()(&working).expect("digest"));
        let failed = HashMap::from([(5, Outcome::GaveUp("could not connect to prod".to_owned()))]);
        edits.poll(&failed, fs.stat(), fs.digest());
        assert_eq!(edits.get(id).unwrap().phase, Phase::Failed);

        for _ in 0..5 {
            assert_eq!(
                edits.poll(&quiet, fs.stat(), fs.digest()),
                Vec::new(),
                "nothing moved, so there is nothing new to try"
            );
        }
    }

    #[test]
    fn an_ordinary_failure_still_lets_the_next_save_through() {
        let scratch = root("an_ordinary_failure_still_lets_the_next_save_through");
        // The connection came back, or the disk emptied. Refusing to try again
        // would leave the user editing a file with nowhere to go.
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello\n");
        let working = edits.get(id).expect("session").working.clone();
        let quiet = HashMap::new();

        fs.write(&working, "one\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        edits.poll(&quiet, fs.stat(), fs.digest());
        edits.saving(id, 3, fs.digest()(&working).expect("digest"));
        let failed = HashMap::from([(3, Outcome::GaveUp("could not connect to prod".to_owned()))]);
        edits.poll(&failed, fs.stat(), fs.digest());
        assert_eq!(edits.get(id).unwrap().phase, Phase::Failed);

        fs.write(&working, "two\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        assert_eq!(
            edits.poll(&quiet, fs.stat(), fs.digest()).len(),
            1,
            "a failure that retrying could fix does not end the session"
        );
    }

    #[test]
    fn pressing_save_again_after_a_failure_is_the_retry() {
        let scratch = root("pressing_save_again");
        // The gesture a person actually makes: the connection came back, so
        // they press Ctrl+S again. That writes the *same bytes* and moves the
        // mtime — so a block keyed on the digest alone would refuse the one
        // retry anybody performs, which is why the whole `Seen` is compared.
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello\n");
        let working = edits.get(id).expect("session").working.clone();
        let quiet = HashMap::new();

        fs.write(&working, "mine\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        edits.poll(&quiet, fs.stat(), fs.digest());
        edits.saving(id, 6, fs.digest()(&working).expect("digest"));
        edits.poll(
            &HashMap::from([(6, Outcome::GaveUp("could not connect".to_owned()))]),
            fs.stat(),
            fs.digest(),
        );
        assert_eq!(edits.poll(&quiet, fs.stat(), fs.digest()), Vec::new());

        // Same content, written again. The fake bumps its tick, which is what a
        // real editor does to the mtime.
        fs.write(&working, "mine\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        assert_eq!(
            edits.poll(&quiet, fs.stat(), fs.digest()).len(),
            1,
            "saving again is how a person retries, and it has to work"
        );
    }

    #[test]
    fn a_save_whose_job_vanished_stops_rather_than_guessing() {
        let scratch = root("a_save_whose_job_vanished");
        // "Clear finished" between the save landing and the next poll seeing it
        // takes the job out of the queue. Reading that as a failure leaves
        // `agreed` pointing at a version the server may no longer have — and
        // the *next* save then reports that somebody changed the file while the
        // user was editing. That somebody is the user.
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello\n");
        let working = edits.get(id).expect("session").working.clone();
        let quiet = HashMap::new();

        fs.write(&working, "edited\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        edits.poll(&quiet, fs.stat(), fs.digest());
        edits.saving(id, 8, fs.digest()(&working).expect("digest"));
        edits.poll(
            &HashMap::from([(8, Outcome::Unknown)]),
            fs.stat(),
            fs.digest(),
        );

        let session = edits.get(id).expect("session");
        assert_eq!(session.phase, Phase::Failed);
        assert!(
            session.note.contains("not known"),
            "and it says so rather than accusing anybody: {}",
            session.note
        );
        // Nothing further, even after another edit: the comparison it would
        // make is against a digest that may already be wrong.
        fs.write(&working, "and more\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        assert_eq!(edits.poll(&quiet, fs.stat(), fs.digest()), Vec::new());
    }

    #[test]
    fn a_restart_never_hands_out_an_id_that_already_has_a_directory() {
        // Ids name directories, and the working copies in them are never
        // deleted on the way out — so counting from 1 again would hand the very
        // next Ctrl+E an id whose directory already holds somebody's unsent
        // work, and the first thing a new session does is download over it.
        let root = root("a_restart_never_hands_out_an_id");
        let mut before = Edits::new();
        let (first, working, _) = before.begin(&root, "prod", "/srv/app.conf").expect("begin");
        std::fs::write(&working, "never sent\n").expect("write");

        // The daemon restarts. The directory is still there, on purpose.
        let mut after = Edits::resuming(&root);
        let (again, path, _) = after.begin(&root, "prod", "/srv/app.conf").expect("begin");
        assert_ne!(first, again, "a fresh session must not land on an old one");
        assert_ne!(working, path);
        assert_eq!(
            std::fs::read_to_string(&working).expect("the orphan survived"),
            "never sent\n"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_fetch_that_never_landed_leaves_nothing_behind() {
        // `Kept` for a path that was never written names a file that is not
        // there, which is a worse answer than either real one — and it leaves
        // an empty directory for the next startup to report as an orphan.
        let root = root("a_fetch_that_never_landed_leaves_nothing");
        let mut edits = Edits::new();
        let (id, working, _) = edits
            .begin(&root, "prod", "/srv/never.conf")
            .expect("begin");
        assert_eq!(edits.get(id).unwrap().unsent(), None);
        assert_eq!(edits.end(id), Some(Ended::Removed));
        assert!(!working.parent().unwrap().exists());
    }

    #[test]
    fn a_file_edited_back_to_what_the_server_has_sends_nothing() {
        let scratch = root("a_file_edited_back_to_what_the_server_has_sends_nothing");
        let fs = Fake::default();
        let mut edits = Edits::new();
        let id = opened(&mut edits, &fs, &scratch, "hello\n");
        let working = edits.get(id).expect("session").working.clone();
        let quiet = HashMap::new();

        fs.write(&working, "changed\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        fs.write(&working, "hello\n");
        edits.poll(&quiet, fs.stat(), fs.digest());
        assert_eq!(
            edits.poll(&quiet, fs.stat(), fs.digest()),
            Vec::new(),
            "the size and time moved, and the contents did not — an inotify event \
             would have said otherwise, which is why the digest is the answer"
        );
    }

    #[test]
    fn asking_for_a_file_already_open_gives_back_the_session_it_has() {
        // Two sessions on one file would be two working copies racing to the
        // same path, and the one that landed second would win on arrival order.
        let mut edits = Edits::new();
        let root = root("asking_for_a_file_already_open_gives_back_the_session_it_has");
        let (first, path, fresh) = edits.begin(&root, "prod", "/srv/app.conf").expect("begin");
        let (again, same, twice) = edits.begin(&root, "prod", "/srv/app.conf").expect("begin");
        assert_eq!(first, again);
        assert_eq!(path, same);
        assert!(
            fresh && !twice,
            "the second ask must not queue a second fetch"
        );
        assert_eq!(edits.sessions().len(), 1);
        // A different host with the same path is a different file.
        let (other, ..) = edits
            .begin(&root, "staging", "/srv/app.conf")
            .expect("begin");
        assert_ne!(first, other);
    }

    #[test]
    fn ending_a_session_with_unsent_work_keeps_the_file() {
        let fs = Fake::default();
        let mut edits = Edits::new();
        let root = root("ending_a_session_with_unsent_work_keeps_the_file");
        let id = opened(&mut edits, &fs, &root, "hello\n");
        let working = edits.get(id).expect("session").working.clone();
        // Write for real this time: `end` touches the actual filesystem.
        std::fs::write(&working, "typed but never sent\n").expect("write");
        fs.write(&working, "typed but never sent\n");
        edits.poll(&HashMap::new(), fs.stat(), fs.digest());

        assert_eq!(
            edits.end(id),
            Some(Ended::Kept {
                working: working.clone()
            }),
            "a working copy is something a person typed, and this daemon does not \
             destroy those to tidy up"
        );
        assert!(working.exists());
        std::fs::remove_dir_all(working.parent().unwrap()).ok();
    }

    #[test]
    fn ending_a_clean_session_removes_the_working_copy() {
        let fs = Fake::default();
        let mut edits = Edits::new();
        let root = root("ending_a_clean_session_removes_the_working_copy");
        let (id, working, _) = edits
            .begin(&root, "prod", "/srv/clean.conf")
            .expect("begin");
        edits.fetching(id, 1);
        std::fs::write(&working, "hello\n").expect("write");
        fs.write(&working, "hello\n");
        edits.poll(&HashMap::from([(1, Outcome::Done)]), fs.stat(), fs.digest());
        assert_eq!(edits.get(id).unwrap().unsent(), Some(false));

        assert_eq!(edits.end(id), Some(Ended::Removed));
        assert!(!working.exists());
        assert!(
            !working.parent().unwrap().exists(),
            "the whole directory, because an editor leaves swap files beside it"
        );
    }

    #[test]
    fn a_save_made_just_before_ending_is_not_deleted() {
        // Save, then Stop editing, inside one poll interval. `end` used to ask
        // the last poll, which had seen the old bytes, and removed the
        // directory: the save was then neither on disk nor on the server.
        let fs = Fake::default();
        let mut edits = Edits::new();
        let root = root("a_save_made_just_before_ending_is_not_deleted");
        let (id, working, _) = edits.begin(&root, "prod", "/srv/late.conf").expect("begin");
        edits.fetching(id, 1);
        std::fs::write(&working, "hello\n").expect("write");
        fs.write(&working, "hello\n");
        edits.poll(&HashMap::from([(1, Outcome::Done)]), fs.stat(), fs.digest());
        assert_eq!(edits.get(id).unwrap().unsent(), Some(false));

        // The save. No poll in between.
        std::fs::write(&working, "typed just now\n").expect("write");
        assert_eq!(
            edits.end(id),
            Some(Ended::Kept {
                working: working.clone()
            })
        );
        assert_eq!(
            std::fs::read_to_string(&working).unwrap(),
            "typed just now\n"
        );
        std::fs::remove_dir_all(working.parent().unwrap()).ok();
    }

    #[test]
    fn a_half_finished_fetch_keeps_what_is_on_disk() {
        let scratch = root("a_half_finished_fetch_keeps_what_is_on_disk");
        // `unsent` is unknown, not false: there is nothing to compare against,
        // and answering "no" would be a claim rather than an absence. So the
        // filesystem decides — and a partial download is something rather than
        // nothing, which means it is kept.
        let mut edits = Edits::new();
        let (id, working, _) = edits
            .begin(&scratch, "prod", "/srv/half.conf")
            .expect("begin");
        std::fs::write(&working, "half a d").expect("write");
        assert_eq!(edits.get(id).unwrap().unsent(), None);
        assert_eq!(
            edits.end(id),
            Some(Ended::Kept {
                working: working.clone()
            })
        );
        assert!(working.exists());
        std::fs::remove_dir_all(working.parent().unwrap()).ok();
    }

    #[test]
    fn the_digest_is_of_the_file_on_disk() {
        let scratch = root("the_digest_is_of_the_file_on_disk");
        let dir = scratch.join("digest");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("f");
        std::fs::write(&path, b"hello\n").expect("write");
        assert_eq!(
            digest_of(&path).as_deref(),
            // sha256("hello\n")
            Some("5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03")
        );
        assert_eq!(digest_of(&dir.join("missing")), None);
        std::fs::remove_dir_all(&dir).ok();
    }
}
