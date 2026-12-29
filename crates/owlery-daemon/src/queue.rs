// SPDX-License-Identifier: GPL-3.0-or-later

//! The transfer queue, and the part of it that has to survive a crash.
//!
//! The queue has to persist "across restarts and reconnects".
//! That is not a nicety: the whole point of a daemon owning transfers is that closing
//! the window, or the machine rebooting, does not lose work. So the queue is written
//! to disk on every state change, and the write has to be crash-safe — a queue file
//! truncated by a power cut is worse than no queue file, because the user believes
//! their transfers are still pending.

use crate::download_stage::DownloadStage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

/// Which way the bytes go. Named from the user's side of the screen, not the
/// protocol's: people upload and download, they do not `put` and `get`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Upload,
    Download,
}

/// The interactive FTP client can check a free name just before RNTO but
/// FTP has no atomic create-if-absent. Keep this distinct from the strict
/// guarantee required by unattended jobs. Never downgrade them on resume.
pub(crate) const FTP_INTERACTIVE_ADD: &str = "owlery:interactive-ftp-add";

pub(crate) fn expects_free_name(expected: &str) -> bool {
    matches!(
        expected,
        crate::automation::EXPECT_ABSENT | FTP_INTERACTIVE_ADD
    )
}

/// Where a job is in its life.
///
/// There is deliberately no `Running` variant that can be *loaded* from disk — see
/// [`Queue::load`]. Nothing is running immediately after a restart, and a queue that
/// claims otherwise shows the user a progress bar that will never move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum JobState {
    Queued,
    Running,
    Paused,
    /// Ended without transferring everything. The try count lives on [`Job`], not
    /// here: it has to survive the job being moved back to `Queued` for a retry,
    /// and holding it inside the state it is about to leave loses it every time.
    Failed {
        reason: String,
    },
    Done,
}

/// What a user can ask of a job from the queue panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Pause,
    Resume,
    Retry,
}

/// What a job does.
///
/// Everything but a transfer acts on the **remote** side, and that is not an
/// oversight: a local delete or rename needs no connection and finishes in
/// microseconds, so queueing one would buy nothing but a row that is already
/// gone by the time it is drawn. The daemon does those inline (see
/// `service::FilesService`) and journals them the same way. What lands here is
/// the work that needs an ssh session — which is exactly the work that can be
/// slow, fail, and want retrying.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Op {
    /// Move bytes between `local` and `remote`.
    Transfer {
        direction: Direction,
        /// Delete the source once the bytes are committed at the far end.
        ///
        /// This is what makes a **move** a move, and it is a flag on transfer
        /// rather than an `Op` of its own because the two share everything that
        /// matters — the same staging, the same verification, the same conflict
        /// question, the same retries. A separate variant would be that whole
        /// path written twice, and the copy that drifted would be the one that
        /// deletes something.
        ///
        /// The removal happens **in the engine, after the rename commits**, for
        /// the same reason the window moves no bytes: a move whose delete lived
        /// in the UI would lose the source if the window closed between the two
        /// halves, which is the one outcome a move must never have.
        #[serde(default)]
        and_remove_source: bool,
        /// Refuse to replace the destination unless it still hashes to this.
        ///
        /// A free destination in a reviewed plan must still be free at
        /// commit. See `EXPECT_ABSENT` and `FTP_INTERACTIVE_ADD`. An edit
        /// session or approved replacement can instead specify a digest.
        /// Legacy transfers and interactive confirmed overwrites carry None.
        ///
        /// A field on `Transfer` and not an `Op` of its own, for the same
        /// reason `and_remove_source` is one: the two share the staging, the
        /// verification, the retries and the snapshot, and a separate path
        /// would be all of that written twice with the copy that drifted being
        /// the one that overwrites something.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        only_if_unchanged: Option<String>,
    },
    /// Delete `remote`, keeping a copy of it first when it is small enough.
    ///
    /// Keeping the copy means *downloading* it, which is why a delete is a
    /// queued job with a progress bar and not a fire-and-forget call.
    Delete,
    /// Remove an already-empty directory: `remote` when `side` is remote,
    /// `local` when it is local.
    ///
    /// Separate from [`Op::Delete`] so that a tree comes apart in an order the
    /// server can check: the contents are deleted first, and a directory that
    /// still has something in it refuses rather than taking it with it.
    ///
    /// **This is the one non-transfer op that can act on the local side**, and
    /// the exception has a reason. Local work is otherwise done inline by
    /// `FilesService`, because queueing something that finishes in microseconds
    /// buys only a stale row. But a *move* has to remove the source directories
    /// after their files have gone, and "after" is exactly what a queue is —
    /// run inline, a local removal would fire while the uploads were still
    /// going and fail on a directory that is not empty yet.
    RemoveDir { side: crate::journal::Side },
    /// Rename `remote` to `to`, refusing if that name is taken.
    Rename { to: String },
    /// Create `remote` as a directory.
    MakeDir,
}

impl Op {
    /// Which way a transfer goes, or `None` for the jobs that move no bytes.
    #[must_use]
    pub fn direction(&self) -> Option<Direction> {
        match self {
            Op::Transfer { direction, .. } => Some(*direction),
            _ => None,
        }
    }

    /// Whether finishing this job also removes where it came from.
    #[must_use]
    pub const fn removes_source(&self) -> bool {
        matches!(
            self,
            Op::Transfer {
                and_remove_source: true,
                ..
            }
        )
    }

    /// A short word for what this job is doing, for a queue row and for logs.
    #[must_use]
    pub fn verb(&self) -> &'static str {
        match self {
            Op::Transfer {
                and_remove_source: true,
                ..
            } => "move",
            Op::Transfer {
                direction: Direction::Upload,
                ..
            } => "upload",
            Op::Transfer {
                direction: Direction::Download,
                ..
            } => "download",
            Op::Delete | Op::RemoveDir { .. } => "delete",
            Op::Rename { .. } => "rename",
            Op::MakeDir => "new folder",
        }
    }
}

/// A manual transfer may resume only against the same destination.
/// Reviewed transfers already carry a digest or a free-name requirement.
/// Retained uploads use the snapshot ID in `Job::kept_earlier` directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum InitialDestination {
    Local(Option<crate::transfer_check::LocalVersion>),
    RemoteAbsent,
    Remote([u8; 32]),
}

/// Permission to remove the original belongs to one version, even if
/// the transport would otherwise restart an upload after an edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum MoveSource {
    Local(Option<crate::transfer_check::LocalVersion>),
    Remote([u8; 32]),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// Deserialized through [`StoredJob`] so that queue files written before a job
// could be anything but a transfer still load. A dropped queue file is not
// merely tidy-up: it is somebody's pending work, and losing it silently on an
// upgrade is the same class of surprise as losing it in a crash.
#[serde(from = "StoredJob")]
pub struct Job {
    pub id: u64,
    /// What this job does. Which of `local` and `remote` it acts on, and
    /// whether it moves bytes at all, is decided here and nowhere else.
    pub op: Op,
    /// Absolute local path. Unused by the jobs that only touch the server.
    pub local: PathBuf,
    /// Remote path, as the server sees it.
    pub remote: String,
    /// Private remote upload staging, persisted before writing any bytes there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_staging: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) local_staging: Option<DownloadStage>,
    /// Digest explicitly reviewed before an agent/CLI deletion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_guard: Option<String>,
    /// What was at the destination when the first attempt began, if no
    /// retained copy or explicit precondition already records that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) initial_destination: Option<InitialDestination>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) move_source: Option<MoveSource>,
    /// The previous version this upload kept before staging any bytes.
    ///
    /// The server might lose the original during a non-atomic replace.
    /// A retry that finds the destination gone still needs its snapshot
    /// for Undo. This also covers old queues from the FTP delete fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_earlier: Option<String>,
    /// Written and synced immediately before an operation that cannot safely
    /// be repeated. Losing the reply does not mean the server did nothing.
    /// Keep the flag on an unconfirmed failure, including across a restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) dispatched: bool,
    /// Host alias, resolved by ssh(1) against ssh_config — not a hostname.
    pub host: String,
    pub state: JobState,
    /// Bytes already transferred. Survives restarts so a resumed job continues from
    /// the byte offset rather than starting again.
    pub bytes_done: u64,
    /// `None` when the size is not yet known.
    pub bytes_total: Option<u64>,
    /// How fast this job is moving right now, measured by [`crate::rate::Meter`].
    /// `None` when it is not running, or is running and has not yet been going
    /// long enough to say.
    ///
    /// **Deliberately not persisted**, and skipped by serde rather than merely
    /// never written: every other field here is state a restart must recover,
    /// and this is the one that a restart must *forget*. A speed loaded from the
    /// queue file is a speed from before the daemon died, attached to a job that
    /// is now sitting still — the queue panel would draw a live-looking rate and
    /// an ETA counting down for a transfer that is not happening.
    #[serde(skip)]
    pub bytes_per_second: Option<u64>,
    /// How many times this job has been tried and failed. Survives state
    /// changes, which is the whole point — see [`JobState::Failed`].
    pub attempts: u32,
}

/// Give up after this many attempts. Matches the "attempt 2 of 5" the queue
/// panel shows in the design.
///
/// Lives here rather than in the engine because it stopped being only the
/// engine's business: a client reporting what a run came to has to know whether
/// a failed job is *finished* failing or is on its way back to `Queued`, and a
/// window that answered that by hardcoding the daemon's retry policy would be
/// wrong the day the policy changed. [`Job::will_be_retried`] is the one place
/// the rule is written; `service::JobView` carries the answer across the bus.
pub const MAX_ATTEMPTS: u32 = 5;

impl Job {
    /// Whether the engine intends to try this job again.
    ///
    /// The difference between "failed" and "gave up", which the state alone
    /// cannot tell apart: a job sitting in `Failed` between backoffs is already
    /// on its way back to `Queued`, so counting it as a final outcome would
    /// report a failure the daemon is in the middle of fixing.
    #[must_use]
    pub fn will_be_retried(&self) -> bool {
        !self.dispatched
            && matches!(self.state, JobState::Failed { .. })
            && self.attempts < MAX_ATTEMPTS
    }

    pub(crate) fn finishing(&self) -> bool {
        self.dispatched && self.state == JobState::Running
    }

    pub(crate) fn unconfirmed(&self) -> String {
        let action = match self.op {
            Op::Delete | Op::RemoveDir { .. } => "deletion",
            Op::MakeDir => "folder creation",
            _ => self.op.verb(),
        };
        let mut reason = format!("Owlery could not confirm the {action}. Check both folders.");
        if self.kept_earlier.is_some() {
            reason.push_str(" To recover the previous version, move any new file aside and use Undo in History.");
        }
        reason
    }

    /// Whether this job still has work left. Used to decide what to pick up after a
    /// restart and what to show in the "still to do" count.
    pub fn is_pending(&self) -> bool {
        matches!(
            self.state,
            JobState::Queued | JobState::Running | JobState::Paused | JobState::Failed { .. }
        )
    }

    /// The path this job is about — *the file the user picked*.
    ///
    /// For a transfer that is the source end, not the destination: the two
    /// usually share a basename but not always, and "keep both" is exactly when
    /// they differ. A queue row that renamed itself to `report (2).txt` while
    /// the user was watching `report.txt` would be reporting the answer to a
    /// question they asked, as though it were the thing they asked about.
    ///
    /// For everything else there is only one path, and it is this one.
    ///
    /// Decided here so a queue row and a log line cannot disagree about which
    /// file a job concerns.
    #[must_use]
    pub fn subject(&self) -> String {
        match self.op {
            Op::Transfer {
                direction: Direction::Upload,
                ..
            }
            | Op::RemoveDir {
                side: crate::journal::Side::Local,
            } => self.local.to_string_lossy().into_owned(),
            _ => self.remote.clone(),
        }
    }
}

/// A job as it appears in the queue file.
///
/// Read-only shim. `op` is absent in files written by the version where every
/// job was a transfer, and `direction` sat at the top level; either shape loads,
/// and only the current one is ever written.
#[derive(Debug, Deserialize)]
struct StoredJob {
    id: u64,
    #[serde(default)]
    op: Option<Op>,
    /// The old top-level field. Folded into `op` and never written again.
    #[serde(default)]
    direction: Option<Direction>,
    local: PathBuf,
    remote: String,
    #[serde(default)]
    remote_staging: Option<String>,
    #[serde(default)]
    local_staging: Option<DownloadStage>,
    #[serde(default)]
    delete_guard: Option<String>,
    #[serde(default)]
    initial_destination: Option<InitialDestination>,
    #[serde(default)]
    move_source: Option<MoveSource>,
    #[serde(default)]
    kept_earlier: Option<String>,
    #[serde(default)]
    dispatched: bool,
    host: String,
    state: JobState,
    #[serde(default)]
    bytes_done: u64,
    #[serde(default)]
    bytes_total: Option<u64>,
    #[serde(default)]
    attempts: u32,
}

impl From<StoredJob> for Job {
    fn from(s: StoredJob) -> Job {
        let op = s.op.unwrap_or(Op::Transfer {
            and_remove_source: false,
            only_if_unchanged: None,
            // A file with neither is not a shape we ever wrote. Downloading is
            // the harmless reading of the two: it would write to a local path
            // the user chose, where an upload would write to a server.
            direction: s.direction.unwrap_or(Direction::Download),
        });
        Job {
            id: s.id,
            op,
            local: s.local,
            remote: s.remote,
            remote_staging: s.remote_staging,
            local_staging: s.local_staging,
            delete_guard: s.delete_guard,
            initial_destination: s.initial_destination,
            move_source: s.move_source,
            kept_earlier: s.kept_earlier,
            dispatched: s.dispatched,
            host: s.host,
            state: s.state,
            bytes_done: s.bytes_done,
            bytes_total: s.bytes_total,
            // Nothing loaded from disk is moving. See the field.
            bytes_per_second: None,
            attempts: s.attempts,
        }
    }
}

/// An upload removed from the queue before it finished, whose partial state
/// the server may still hold where no listing shows it — an S3 multipart
/// upload's parts, billed until aborted. Removing a job is a queue operation
/// with no connection to hand, so the engine discards these the next time it
/// holds a session to `host`, rather than opening one (and perhaps asking for
/// a password) just to tidy up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Abandoned {
    pub host: String,
    /// The staging name the transport wrote under: `<remote>.filepart`, or a
    /// guarded upload's private stage plus `.filepart`.
    pub staged: String,
    /// Only a private upload assigned by this daemon owns visible files.
    /// Older records may name another program's predictable .filepart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_job: Option<u64>,
    #[serde(skip)]
    cleaning: bool,
}

/// At most this many are remembered; the oldest go first. A host never
/// connected to again would otherwise grow the list for ever.
const MAX_ABANDONED: usize = 256;

#[derive(Debug, Serialize, Deserialize)]
pub struct Queue {
    /// Ordered by id, which is also insertion order — the queue is FIFO, and a
    /// `BTreeMap` keeps that true without a separate ordering field to keep in sync.
    jobs: BTreeMap<u64, Job>,
    #[serde(default = "first_id")]
    next_id: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    abandoned: Vec<Abandoned>,
    // The worker may still be writing when Cancel removes the queue row.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    cancelled_downloads: BTreeMap<u64, (PathBuf, DownloadStage)>,
    #[serde(skip)]
    active_workers: BTreeSet<u64>,
}

/// Ids start at one, and zero is deliberately not a job.
///
/// `io.owlery.History1.Undo` and every method on `io.owlery.Files1` answer with
/// "the job doing this, or `0` if it was already done" — D-Bus has no option
/// type and a separate out-parameter for "was it queued" is a second thing that
/// can disagree with the first. That contract is only true while no real job
/// can be numbered zero. It was not: the first job of a fresh queue got id 0,
/// so the very first delete of a session answered "already done" while it sat
/// queued.
const fn first_id() -> u64 {
    1
}

/// The name an upload stages its bytes under, whatever its progress.
fn staging_name(job: &Job) -> Option<String> {
    if job.op.direction() == Some(Direction::Upload) {
        if let Some(stage) = &job.remote_staging {
            return Some(format!("{stage}.filepart"));
        }
    }
    // A queue from before private staging may still carry an old upload.
    match &job.op {
        Op::Transfer {
            direction: Direction::Upload,
            only_if_unchanged: None,
            ..
        } => Some(format!("{}.filepart", job.remote)),
        _ => None,
    }
}

/// What an upload being removed may have left on the server: only one that
/// has started and not finished.
fn staged_partial(job: &Job) -> Option<String> {
    if job.state == JobState::Done
        || (job.remote_staging.is_none() && job.attempts == 0 && job.bytes_done == 0)
    {
        // A running job's first attempt has `attempts == 0` and may not have
        // reported a byte yet, but the engine sees its removal itself.
        return None;
    }
    staging_name(job)
}

impl Default for Queue {
    fn default() -> Self {
        Queue {
            jobs: BTreeMap::new(),
            next_id: first_id(),
            abandoned: Vec::new(),
            cancelled_downloads: BTreeMap::new(),
            active_workers: BTreeSet::new(),
        }
    }
}

impl Queue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue a transfer.
    pub fn enqueue(
        &mut self,
        direction: Direction,
        host: String,
        local: PathBuf,
        remote: String,
    ) -> u64 {
        self.enqueue_op(
            Op::Transfer {
                direction,
                and_remove_source: false,
                only_if_unchanged: None,
            },
            host,
            local,
            remote,
        )
    }

    /// Queue anything the engine knows how to do.
    ///
    /// `local` is meaningless for the operations that only touch the server;
    /// they pass an empty path rather than the trait growing a second enqueue
    /// with a different argument list for every op.
    pub fn enqueue_op(&mut self, op: Op, host: String, local: PathBuf, remote: String) -> u64 {
        // Capture a local original before the job waits behind other work.
        // An unreadable or missing file cannot authorize a later deletion.
        let move_source =
            (op.removes_source() && op.direction() == Some(Direction::Upload)).then(|| {
                MoveSource::Local(
                    crate::transfer_check::LocalVersion::read(&local)
                        .ok()
                        .flatten(),
                )
            });
        let id = self.next_id;
        self.next_id += 1;
        self.jobs.insert(
            id,
            Job {
                id,
                op,
                local,
                remote,
                remote_staging: None,
                local_staging: None,
                delete_guard: None,
                initial_destination: None,
                move_source,
                kept_earlier: None,
                dispatched: false,
                host,
                state: JobState::Queued,
                bytes_done: 0,
                bytes_total: None,
                bytes_per_second: None,
                attempts: 0,
            },
        );
        id
    }

    pub(crate) fn is_running(&self, id: u64) -> bool {
        self.get(id).is_some_and(|j| j.state == JobState::Running)
    }

    /// Both staging paths save this record before moving a byte. A paused
    /// job also needs it: resuming is not fresh permission to replace.
    pub(crate) fn remember_destination(
        &mut self,
        id: u64,
        initial: Option<InitialDestination>,
        snapshot: Option<String>,
    ) -> bool {
        let Some(job) = self.jobs.get_mut(&id) else {
            return false;
        };
        if job.initial_destination.is_none() && job.kept_earlier.is_none() {
            job.initial_destination = initial;
            job.kept_earlier = snapshot;
        }
        true
    }

    /// The last cancellation check and the durable intent are one operation
    /// under the queue lock. Release it before waiting for the server.
    pub(crate) fn before_request(
        &mut self,
        path: &Path,
        id: u64,
        snapshot: Option<String>,
    ) -> Result<(), String> {
        let Some(job) = self
            .jobs
            .get_mut(&id)
            .filter(|j| j.state == JobState::Running && !j.dispatched)
        else {
            return Err("Stopped before the final request.".into());
        };
        job.dispatched = true;
        let prior = std::mem::replace(&mut job.kept_earlier, snapshot);
        if let Err(e) = self.save(path) {
            let job = self.jobs.get_mut(&id).expect("queue is locked");
            job.dispatched = false;
            job.kept_earlier = prior;
            return Err(format!("Could not save the queue. No request was sent. Check the free disk space and permissions. {e}"));
        }
        Ok(())
    }

    /// A local publish failed or the server demonstrably left the stage
    /// in place. A retry must still check the original preconditions.
    pub(crate) fn not_committed(&mut self, id: u64) {
        if let Some(job) = self.jobs.get_mut(&id) {
            job.dispatched = false;
        }
    }

    pub(crate) fn require_review(&mut self, id: u64, reason: String) {
        if let Some(job) = self.jobs.get_mut(&id) {
            job.dispatched = true;
            self.set_state(id, JobState::Failed { reason });
        }
    }

    pub fn get(&self, id: u64) -> Option<&Job> {
        self.jobs.get(&id)
    }

    pub fn set_delete_guard(&mut self, id: u64, digest: String) -> bool {
        let Some(job) = self.jobs.get_mut(&id) else {
            return false;
        };
        if !matches!(job.op, Op::Delete) {
            return false;
        }
        job.delete_guard = Some(digest);
        true
    }

    pub(crate) fn set_local_staging(&mut self, id: u64, stage: Option<DownloadStage>) {
        if let Some(job) = self.jobs.get_mut(&id) {
            job.local_staging = stage;
        }
    }

    /// Pin the first remote version before staging. Older interrupted moves
    /// have no trustworthy record of the original, so need a fresh decision.
    pub(crate) fn remember_move_source(&mut self, id: u64, current: MoveSource) -> bool {
        let Some(job) = self.jobs.get_mut(&id) else {
            return false;
        };
        if let Some(original) = job.move_source {
            return original == current;
        }
        if job.remote_staging.is_some() || job.local_staging.is_some() || job.bytes_done > 0 {
            return false;
        }
        job.move_source = Some(current);
        true
    }

    pub fn set_remote_staging(&mut self, id: u64, path: String) -> bool {
        let Some(job) = self.jobs.get_mut(&id) else {
            return false;
        };
        job.remote_staging = Some(path);
        true
    }

    pub fn jobs(&self) -> impl Iterator<Item = &Job> {
        self.jobs.values()
    }

    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    pub fn pending(&self) -> usize {
        self.jobs.values().filter(|j| j.is_pending()).count()
    }

    /// Returns false when the job is gone, so callers can report "no such job"
    /// rather than silently succeeding.
    pub fn set_state(&mut self, id: u64, state: JobState) -> bool {
        match self.jobs.get_mut(&id) {
            Some(job) => {
                // Leaving Running means the bytes have stopped, whatever the
                // reason — paused, cancelled, finished, failed, or picked back
                // up as Queued after a restart. Clearing the rate here rather
                // than at each of those call sites is what makes "a job that is
                // not running has no speed" a property of the queue instead of a
                // rule five writers have to remember: a paused row still showing
                // 8 MB/s is a row claiming work is happening.
                if state != JobState::Running {
                    job.bytes_per_second = None;
                }
                if state == JobState::Done && job.dispatched {
                    job.dispatched = false;
                    job.initial_destination = None;
                    job.move_source = None;
                    job.kept_earlier = None;
                }
                job.state = state;
                true
            }
            None => false,
        }
    }

    pub fn set_progress(&mut self, id: u64, done: u64, total: Option<u64>) -> bool {
        match self.jobs.get_mut(&id) {
            Some(job) => {
                job.bytes_done = done;
                if total.is_some() {
                    job.bytes_total = total;
                }
                true
            }
            None => false,
        }
    }

    /// Record the measured speed of a running job.
    ///
    /// Separate from [`Queue::set_progress`] because the two have different
    /// lifetimes: `bytes_done` is durable and is a resume point, this is a
    /// display value that dies with the run. `None` means "not known", which is
    /// what a transfer reports for its first second — see [`crate::rate`].
    pub fn set_rate(&mut self, id: u64, bytes_per_second: Option<u64>) -> bool {
        match self.jobs.get_mut(&id) {
            Some(job) => {
                job.bytes_per_second = bytes_per_second;
                true
            }
            None => false,
        }
    }

    /// Fail a job for good, with no further automatic tries.
    ///
    /// For the failures that retrying cannot fix. A plain `set_state(Failed)`
    /// says nothing about attempts, so the engine's requeue picks it straight
    /// back up — and with no backoff deadline recorded either, that is a tight
    /// loop rather than a slow one: the half-done move re-uploaded and re-failed
    /// every five milliseconds, which no user would ever see as anything but a
    /// row flickering for ever.
    ///
    /// Spending the attempts rather than adding a separate "final" flag, because
    /// [`Job::will_be_retried`] is the one question everything already asks, and
    /// a second way of saying the same thing is a second way for them to
    /// disagree. Manual **Retry** still works: it resets the count, which is
    /// exactly the right meaning — a person pressing it is asserting that
    /// something changed.
    pub fn give_up(&mut self, id: u64, reason: String) -> bool {
        match self.jobs.get_mut(&id) {
            Some(job) => job.attempts = MAX_ATTEMPTS,
            None => return false,
        }
        self.set_state(id, JobState::Failed { reason })
    }

    /// Record another failed try and hand back the new count.
    /// Never hand out `id` or anything below it.
    pub fn reserve_through(&mut self, id: u64) {
        self.next_id = self.next_id.max(id.saturating_add(1));
    }

    /// Set what an earlier attempt kept ([`Job::kept_earlier`]), handing back
    /// what was there before.
    pub fn set_kept_earlier(&mut self, id: u64, kept: Option<String>) -> Option<String> {
        self.jobs
            .get_mut(&id)
            .and_then(|job| std::mem::replace(&mut job.kept_earlier, kept))
    }

    /// Every kept version a job is still carrying, for the startup prune.
    pub fn kept_earlier(&self) -> impl Iterator<Item = &str> {
        self.jobs
            .values()
            .filter_map(|job| job.kept_earlier.as_deref())
    }

    pub fn bump_attempts(&mut self, id: u64) -> u32 {
        match self.jobs.get_mut(&id) {
            Some(job) => {
                job.attempts += 1;
                job.attempts
            }
            None => 0,
        }
    }

    pub fn remove(&mut self, id: u64) -> Option<Job> {
        if self.get(id).is_some_and(Job::finishing) {
            return None;
        }
        let job = self.jobs.remove(&id)?;
        if let Some(stage) = &job.local_staging {
            if self.active_workers.contains(&id) {
                self.cancelled_downloads
                    .insert(id, (job.local.clone(), stage.clone()));
            } else {
                stage.discard(&job.local);
            }
        }
        self.abandon(&job);
        Some(job)
    }

    /// Remember what an unfinished upload being removed may have left.
    fn abandon(&mut self, job: &Job) {
        let Some(staged) = staged_partial(job) else {
            return;
        };
        let entry = Abandoned {
            host: job.host.clone(),
            staged,
            private_job: job.remote_staging.as_ref().map(|_| job.id),
            cleaning: false,
        };
        if !self.abandoned.contains(&entry) {
            self.abandoned.push(entry);
        }
        if self.abandoned.len() > MAX_ABANDONED {
            let excess = self.abandoned.len() - MAX_ABANDONED;
            self.abandoned.drain(..excess);
        }
    }

    /// Claim cleanup only after the cancelled writer has stopped. A crash
    /// during cleanup leaves the record available to the next connection.
    pub fn take_abandoned(&mut self, host: &str) -> Vec<Abandoned> {
        let live: Vec<String> = self
            .jobs
            .values()
            .filter(|j| j.host == host && j.state != JobState::Done)
            .filter_map(staging_name)
            .collect();
        let mut taken = Vec::new();
        self.abandoned.retain_mut(|a| {
            if a.host != host
                || a.cleaning
                || a.private_job
                    .is_some_and(|id| self.active_workers.contains(&id))
            {
                return true;
            }
            if live.contains(&a.staged) {
                // A re-queued legacy upload owns this name again.
                return false;
            }
            a.cleaning = true;
            taken.push(a.clone());
            true
        });
        taken
    }

    pub(crate) fn finish_cleanup(&mut self, entry: &Abandoned, removed: bool) {
        if let Some(i) = self.abandoned.iter().position(|a| a == entry) {
            if removed {
                self.abandoned.remove(i);
            } else {
                self.abandoned[i].cleaning = false;
            }
        }
    }

    /// Carry out a user's Pause, Resume or Retry, if the job is in a state it
    /// makes sense from.
    ///
    /// `Ok(false)` is "already there" — a second click on Pause is not an
    /// error. `Err` names why not. Without this a Pause that arrived just after
    /// a job finished turned `Done` into `Paused`, and the Resume the row then
    /// offered ran the finished upload or delete a second time (2026-12-09).
    pub fn ask(&mut self, id: u64, ask: Ask) -> Result<bool, String> {
        let Some(job) = self.jobs.get_mut(&id) else {
            return Err(format!("no job with id {id}"));
        };
        if job.finishing() {
            return Err("The final request has already started. Wait for the result and check the destination.".into());
        }
        if job.dispatched {
            return Err(job.unconfirmed());
        }
        let to = match (ask, &job.state) {
            (Ask::Pause, JobState::Paused)
            | (Ask::Resume, JobState::Queued | JobState::Running)
            | (Ask::Retry, JobState::Queued | JobState::Running) => return Ok(false),
            // Failed as well: pausing a job between its retries is how the
            // retries are stopped without removing the row.
            (Ask::Pause, JobState::Queued | JobState::Running | JobState::Failed { .. }) => {
                JobState::Paused
            }
            (Ask::Resume, JobState::Paused) => JobState::Queued,
            (Ask::Retry, JobState::Failed { .. } | JobState::Paused) => {
                // A manual retry is the user saying something has changed, so
                // the count starts again (see `service::retry`).
                job.attempts = 0;
                JobState::Queued
            }
            (_, JobState::Done) => return Err("that job has already finished".into()),
            (Ask::Resume, JobState::Failed { .. }) => {
                return Err("that job failed; retry it rather than resume it".into())
            }
        };
        if let Some(stage) = &mut job.local_staging {
            stage.require_comparison();
        }
        self.set_state(id, to);
        Ok(true)
    }

    /// Forget a job's failures. Returns whether there was such a job.
    ///
    /// Tests only now: a user's Retry goes through [`Queue::ask`], which does
    /// this itself. Separate from
    /// `set_state` because forgiving the count is a decision — the engine's own
    /// retries deliberately do *not* do it, or a dead host would be retried for
    /// ever.
    #[cfg(test)]
    pub fn reset_attempts(&mut self, id: u64) -> bool {
        match self.jobs.get_mut(&id) {
            Some(job) => {
                job.attempts = 0;
                true
            }
            None => false,
        }
    }

    /// Remove jobs that can still be cancelled. A review notice is a
    /// record of an uncertain outcome and must be dismissed individually.
    ///
    /// Not `Done` ones: those are cleared by `clear_finished`, which is a
    /// different button meaning a different thing. Cancelling is about stopping
    /// work; clearing is about tidying a record.
    pub fn cancel_pending(&mut self) -> usize {
        let gone: Vec<u64> = self
            .jobs
            .values()
            .filter(|j| j.state != JobState::Done && !j.dispatched)
            .map(|j| j.id)
            .collect();
        for id in &gone {
            self.remove(*id);
        }
        gone.len()
    }

    /// Drops finished jobs. The daemon does not do this on its own — "clear finished"
    /// is a button in the queue panel, because a transfer that vanished by itself is
    /// indistinguishable from one that never happened.
    pub fn clear_finished(&mut self) -> usize {
        let before = self.jobs.len();
        self.jobs.retain(|_, j| j.state != JobState::Done);
        before - self.jobs.len()
    }

    /// The next job that may start, in queue order.
    ///
    /// Transfers are independent of one another and any queued one may go.
    /// Anything else — a delete, a directory removal, a rename, a new folder —
    /// waits while **any job ahead of it is queued or running**. The serial
    /// engine gave exactly that ordering for free, and a move relies on it: it
    /// queues the removal of its source folders *behind* the transfers out of
    /// them, and a `RemoveDir` that started while one was still moving would
    /// find the folder full. With several workers the order has to be a rule,
    /// and this is that rule and no more. One rule for every non-transfer
    /// rather than a dependency graph, because a rename held behind an
    /// unrelated download costs seconds, and a graph with one edge wrong costs
    /// a folder.
    ///
    /// Exactly the serial engine's behaviour, which is narrower than "wait for
    /// everything ahead to finish": a job ahead that is **paused**, or that
    /// **failed and is waiting out its backoff**, does not hold anything up,
    /// because the one-worker engine walked past both of those and started the
    /// next job. Holding on them was tried first and broke two things at once
    /// — a rename queued to undo one that had just failed waited thirty
    /// seconds for retries that could never succeed, and every operation
    /// behind a folder that refuses to go stood still for the whole backoff.
    /// The ordering promise is "after the jobs ahead of you have been
    /// attempted", which is what a move needs and all the serial engine ever
    /// gave.
    pub fn next_runnable(&self) -> Option<u64> {
        let mut busy_ahead = false;
        for job in self.jobs.values() {
            if self.active_workers.contains(&job.id) && job.state == JobState::Queued {
                busy_ahead = true;
                continue;
            }
            if job.state == JobState::Queued {
                if job.op.direction().is_some() || !busy_ahead {
                    return Some(job.id);
                }
                busy_ahead = true;
                continue;
            }
            if job.state == JobState::Running {
                busy_ahead = true;
            }
        }
        None
    }

    /// Take the next runnable job and mark it `Running`, in one step.
    ///
    /// One step because there are several workers: finding a job under one
    /// lock and marking it under the next is a window in which a second
    /// worker finds the same one, and two `ssh` sessions then race to write
    /// one `.filepart`. The caller still checkpoints — persisting is its
    /// business, and it wants to say so on the bus at the same time.
    pub fn claim_next(&mut self) -> Option<u64> {
        let id = self.next_runnable()?;
        self.active_workers.insert(id);
        self.set_state(id, JobState::Running);
        Some(id)
    }

    /// A rapid Pause/Resume cannot hand a second worker the first one's part.
    /// A cancellation is checkpointed while the worker winds down, so even a
    /// crash in that interval leaves a record of the private directory.
    pub(crate) fn release_worker(&mut self, id: u64) -> bool {
        self.active_workers.remove(&id);
        if let Some((local, stage)) = self.cancelled_downloads.remove(&id) {
            stage.discard(&local);
            return true;
        }
        false
    }

    /// Only the process that owns the daemon bus name may perform cleanup.
    pub(crate) fn recover_cancelled_downloads(&mut self) -> bool {
        let pending = std::mem::take(&mut self.cancelled_downloads);
        let changed = !pending.is_empty();
        for (_, (local, stage)) in pending {
            stage.discard(&local);
        }
        changed
    }

    // ---- persistence ------------------------------------------------------

    /// Write the queue so that a crash mid-write cannot corrupt it.
    ///
    /// Temp file in the same directory, fsync, then rename. Rename is atomic within a
    /// filesystem, so a reader sees either the old queue or the new one and never a
    /// half-written file. The fsync matters: without it the rename can land before the
    /// data does, which is exactly the power-cut case this is defending against.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        // The rename is only durable once the directory entry is: without
        // this a power cut can bring back the previous queue.
        if let Some(dir) = path.parent() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    /// Load a queue, repairing the two states that cannot be true at startup.
    ///
    /// A missing file is an empty queue, not an error — first run is not a failure.
    /// A corrupt file is reported, because silently starting empty would tell the user
    /// their pending transfers completed.
    pub fn load(path: &Path) -> Result<Self, LoadError> {
        let body = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(e) => return Err(LoadError::Io(e)),
        };
        let mut queue: Queue = serde_json::from_slice(&body).map_err(LoadError::Parse)?;

        // A transfer can resume its private stage. Never repeat a final
        // operation whose reply might have been lost in the crash.
        for job in queue.jobs.values_mut() {
            if job.dispatched && !matches!(job.state, JobState::Done | JobState::Failed { .. }) {
                job.state = JobState::Failed {
                    reason: job.unconfirmed(),
                };
            } else if job.state == JobState::Running {
                job.state = JobState::Queued;
            }
        }

        // Defend against a hand-edited or truncated file handing out a colliding id.
        let max = queue
            .jobs
            .keys()
            .copied()
            .max()
            .map_or(first_id(), |m| m + 1);
        queue.next_id = queue.next_id.max(max).max(first_id());

        Ok(queue)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("reading the queue file: {0}")]
    Io(#[from] io::Error),
    #[error("the queue file is not valid JSON: {0}")]
    Parse(#[source] serde_json::Error),
}

#[cfg(test)]
mod tests {

    #[test]
    fn guarded_download_cancellation_waits_for_the_writer_even_across_restart() {
        use crate::download_stage::DownloadStage;
        for crash in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let local = root.path().join("target");
            let mut q = Queue::new();
            let id = q.enqueue(
                Direction::Download,
                "host".into(),
                local.clone(),
                "/src".into(),
            );
            assert_eq!(q.claim_next(), Some(id));
            let stage = DownloadStage::create(&local).unwrap();
            let directory = stage.open(&local).unwrap();
            let part = directory.file().with_extension("filepart");
            std::fs::write(&part, b"some bytes").unwrap();
            q.set_local_staging(id, Some(stage.clone()));

            q.enqueue_op(
                Op::RemoveDir {
                    side: crate::journal::Side::Local,
                },
                "host".into(),
                root.path().into(),
                String::new(),
            );
            q.set_state(id, JobState::Paused);
            q.set_state(id, JobState::Queued);
            assert!(!q.is_running(id), "the old progress reporter must stop");
            assert_eq!(
                q.claim_next(),
                None,
                "the first worker still owns the stage"
            );
            q.cancel_pending();
            assert!(part.exists());
            if crash {
                let queue_file = root.path().join("queue.json");
                q.save(&queue_file).unwrap();
                let mut recovered = Queue::load(&queue_file).unwrap();
                assert!(recovered.recover_cancelled_downloads());
            } else {
                assert!(q.release_worker(id));
            }
            assert!(!part.exists());
            assert!(stage.open(&local).is_err());
        }
    }

    #[test]
    fn a_final_request_needs_a_durable_record_and_cannot_be_dispatched_twice() {
        let root = tempfile::tempdir().unwrap();
        let mut q = Queue::new();
        let id = q.enqueue_op(Op::Delete, "server".into(), PathBuf::new(), "/file".into());
        assert_eq!(q.claim_next(), Some(id));
        let path = root.path().join("queue.json");
        q.ask(id, Ask::Pause).unwrap();
        assert!(q.before_request(&path, id, None).is_err());
        q.ask(id, Ask::Resume).unwrap();
        assert!(q.before_request(&path, id, None).is_err());
        q.release_worker(id);
        assert_eq!(q.claim_next(), Some(id));
        let blocked = root.path().join("blocked");
        std::fs::write(&blocked, b"occupied").unwrap();
        assert!(q
            .before_request(&blocked.join("queue"), id, Some("old".into()))
            .is_err());
        assert!(!q.get(id).unwrap().dispatched);
        assert!(q.get(id).unwrap().kept_earlier.is_none());
        q.before_request(&path, id, Some("old".into())).unwrap();
        assert!(q.before_request(&path, id, None).is_err());
        assert!(q.ask(id, Ask::Pause).is_err());
        assert_eq!(q.cancel_pending(), 0);
        assert!(q.remove(id).is_none());
        let mut restored = Queue::load(&path).unwrap();
        let pending = restored.get(id).unwrap();
        assert_eq!(pending.kept_earlier.as_deref(), Some("old"));
        assert!(matches!(pending.state, JobState::Failed { .. }));
        assert!(!pending.will_be_retried());
        assert!(restored.ask(id, Ask::Resume).is_err());
        assert!(restored.ask(id, Ask::Retry).is_err());
        assert_eq!(restored.claim_next(), None);
        let mut journal = crate::journal::Journal::open(root.path().join("journal.jsonl"));
        journal.recover_requests(&restored);
        journal.recover_requests(&restored);
        assert_eq!(journal.entries().len(), 1);
        assert!(journal.entries()[0].is_undoable());
        q.set_state(id, JobState::Done);
        assert!(!q.get(id).unwrap().dispatched);
        assert!(q.get(id).unwrap().kept_earlier.is_none());
    }

    #[test]
    fn a_version_kept_by_a_failed_attempt_survives_restart() {
        // It may be the only copy of a file a failed FTP replace removed, so a
        // restart between the attempts must not lose it, and the startup prune
        // must be able to see it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut q = Queue::new();
        let id = q.enqueue_op(Op::Delete, "prod".into(), PathBuf::new(), "/r".into());
        assert_eq!(q.set_kept_earlier(id, Some("snap-1".into())), None);
        q.save(&path).unwrap();

        let mut q = Queue::load(&path).unwrap();
        assert_eq!(q.kept_earlier().collect::<Vec<_>>(), ["snap-1"]);
        assert_eq!(q.set_kept_earlier(id, None).as_deref(), Some("snap-1"));
        assert_eq!(q.kept_earlier().count(), 0);
    }

    #[test]
    fn reviewed_delete_digest_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut queue = Queue::new();
        let id = queue.enqueue_op(Op::Delete, "host".into(), PathBuf::new(), "/file".into());
        assert!(queue.set_delete_guard(id, "reviewed-digest".into()));
        queue.save(&path).unwrap();
        assert_eq!(
            Queue::load(&path)
                .unwrap()
                .get(id)
                .unwrap()
                .delete_guard
                .as_deref(),
            Some("reviewed-digest")
        );
    }

    #[test]
    fn restarting_a_move_does_not_authorize_removing_a_different_file() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("source");
        let path = root.path().join("queue.json");
        std::fs::write(&file, "first").unwrap();
        let mut queue = Queue::new();
        let mut enqueue = |direction| {
            queue.enqueue_op(
                Op::Transfer {
                    direction,
                    and_remove_source: true,
                    only_if_unchanged: None,
                },
                "server".into(),
                file.clone(),
                "/original".into(),
            )
        };
        let upload = enqueue(Direction::Upload);
        let download = enqueue(Direction::Download);
        let original = MoveSource::Remote([1; 32]);
        assert!(queue.remember_move_source(download, original));
        queue.save(&path).unwrap();
        let mut recovered = Queue::load(&path).unwrap();
        std::fs::write(&file, "new file").unwrap();
        let other = MoveSource::Local(crate::transfer_check::LocalVersion::read(&file).unwrap());
        assert!(!recovered.remember_move_source(upload, other));
        assert!(!recovered.remember_move_source(download, MoveSource::Remote([2; 32])));
        assert!(recovered.remember_move_source(download, original));
    }

    #[test]
    fn remote_upload_staging_survives_a_queue_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("queue.json");
        let mut q = Queue::new();
        let id = q.enqueue_op(
            Op::Transfer {
                direction: Direction::Upload,
                and_remove_source: false,
                only_if_unchanged: Some("agreed".into()),
            },
            "host".into(),
            root.path().join("source"),
            "/srv/destination".into(),
        );
        q.set_remote_staging(id, "/srv/.owlery-upload-owned".into());
        q.save(&path).unwrap();
        let resumed = Queue::load(&path).unwrap();
        assert_eq!(
            resumed.get(id).unwrap().remote_staging.as_deref(),
            Some("/srv/.owlery-upload-owned")
        );
    }

    #[test]
    fn cancelling_pending_work_leaves_the_record_of_what_finished() {
        // Two buttons, two meanings: cancel stops work, clear tidies a record.
        // A cancel-all that swept away the "done" rows would destroy the only
        // evidence that anything succeeded.
        let mut q = Queue::new();
        let done = q.enqueue(Direction::Upload, "h".into(), "/l".into(), "/r".into());
        let running = q.enqueue(Direction::Upload, "h".into(), "/l2".into(), "/r2".into());
        let failed = q.enqueue(Direction::Upload, "h".into(), "/l3".into(), "/r3".into());
        let review = q.enqueue(Direction::Upload, "h".into(), "/l4".into(), "/r4".into());
        q.require_review(review, "check both folders".into());
        q.set_state(done, JobState::Done);
        q.set_state(running, JobState::Running);
        q.set_state(
            failed,
            JobState::Failed {
                reason: "nope".into(),
            },
        );

        assert_eq!(q.cancel_pending(), 2);
        assert_eq!(q.len(), 2);
        assert!(q.get(review).is_some(), "the recovery notice survives");
        assert!(q.get(done).is_some(), "the finished job survives");
    }

    #[test]
    fn a_manual_retry_forgives_the_attempt_count() {
        // The engine's own retries must not do this — a dead host would be
        // retried for ever. A person pressing the button is asserting that
        // something changed, so the count starts again; otherwise a job that
        // had exhausted its attempts would fail once more and give up, which
        // looks exactly like the button not working.
        let mut q = Queue::new();
        let id = q.enqueue(Direction::Download, "h".into(), "/l".into(), "/r".into());
        for _ in 0..5 {
            q.bump_attempts(id);
        }
        assert_eq!(q.get(id).unwrap().attempts, 5);

        assert!(q.reset_attempts(id));
        assert_eq!(q.get(id).unwrap().attempts, 0);
        assert!(!q.reset_attempts(9999), "no such job");
    }
    use super::*;

    /// An upload that started and failed part-way, as a removed job leaves it.
    fn started_upload(q: &mut Queue, host: &str, remote: &str) -> u64 {
        let id = q.enqueue(Direction::Upload, host.into(), "/l".into(), remote.into());
        q.set_progress(id, 4096, Some(9000));
        q.bump_attempts(id);
        q.set_state(
            id,
            JobState::Failed {
                reason: "cut".into(),
            },
        );
        id
    }

    #[test]
    fn a_removed_unfinished_upload_is_remembered_until_its_host_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut q = Queue::new();
        let id = started_upload(&mut q, "bucket", "/big.iso");
        q.remove(id).unwrap();
        // Survives a restart: the daemon may not see that host for days.
        q.save(&path).unwrap();
        let mut q = Queue::load(&path).unwrap();
        assert!(q.take_abandoned("other").is_empty());
        let claimed = q.take_abandoned("bucket");
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].staged, "/big.iso.filepart");
        assert!(claimed[0].private_job.is_none());
        assert!(q.take_abandoned("bucket").is_empty(), "taken once");
        q.save(&path).unwrap();
        assert_eq!(
            Queue::load(&path).unwrap().take_abandoned("bucket"),
            claimed
        );
        q.finish_cleanup(&claimed[0], false);
        assert_eq!(q.take_abandoned("bucket"), claimed);
        q.finish_cleanup(&claimed[0], true);
        assert!(q.take_abandoned("bucket").is_empty());
    }

    #[test]
    fn nothing_is_remembered_for_work_that_never_started_or_finished() {
        let mut q = Queue::new();
        let queued = q.enqueue(Direction::Upload, "bucket".into(), "/l".into(), "/a".into());
        q.remove(queued);
        let done = started_upload(&mut q, "bucket", "/b");
        q.set_state(done, JobState::Done);
        q.remove(done);
        let download = q.enqueue(
            Direction::Download,
            "bucket".into(),
            "/l".into(),
            "/c".into(),
        );
        q.set_progress(download, 10, Some(20));
        q.bump_attempts(download);
        q.remove(download);
        assert!(q.take_abandoned("bucket").is_empty());
    }

    #[test]
    fn a_name_a_queued_job_still_stages_under_is_not_discarded() {
        let mut q = Queue::new();
        let old = started_upload(&mut q, "bucket", "/big.iso");
        q.remove(old);
        // The same file queued again: its upload will continue those parts,
        // or supersede them itself. Discarding would throw its progress away.
        let again = q.enqueue(
            Direction::Upload,
            "bucket".into(),
            "/l".into(),
            "/big.iso".into(),
        );
        assert!(q.take_abandoned("bucket").is_empty());
        // And the entry is gone, not merely skipped.
        q.remove(again);
        assert!(q.take_abandoned("bucket").is_empty());
    }

    #[test]
    fn a_guarded_upload_is_remembered_by_its_private_stage() {
        let mut q = Queue::new();
        let id = q.enqueue_op(
            Op::Transfer {
                direction: Direction::Upload,
                and_remove_source: false,
                only_if_unchanged: Some("digest".into()),
            },
            "bucket".into(),
            "/l".into(),
            "/doc.txt".into(),
        );
        assert_eq!(q.claim_next(), Some(id));
        q.set_remote_staging(id, "/.owlery-upload-Abc123456789123456789123".into());
        q.cancel_pending();
        assert!(q.take_abandoned("bucket").is_empty(), "writer still active");
        q.release_worker(id);
        let stages = q.take_abandoned("bucket");
        assert_eq!(stages.len(), 1);
        assert_eq!(stages[0].private_job, Some(id));
        assert_eq!(
            stages[0].staged,
            "/.owlery-upload-Abc123456789123456789123.filepart"
        );
    }

    #[test]
    fn the_list_is_bounded_and_drops_the_oldest() {
        let mut q = Queue::new();
        for n in 0..(MAX_ABANDONED + 5) {
            let id = started_upload(&mut q, "bucket", &format!("/f{n}"));
            q.remove(id);
        }
        let taken = q.take_abandoned("bucket");
        assert_eq!(taken.len(), MAX_ABANDONED);
        assert_eq!(taken[0].staged, "/f5.filepart");
    }

    fn q() -> Queue {
        let mut q = Queue::new();
        q.enqueue(
            Direction::Upload,
            "prod".into(),
            PathBuf::from("/tmp/a.js"),
            "/srv/a.js".into(),
        );
        q.enqueue(
            Direction::Download,
            "prod".into(),
            PathBuf::from("/tmp/b.sql"),
            "/srv/b.sql".into(),
        );
        q
    }

    #[test]
    fn ids_are_sequential_and_order_is_fifo() {
        let q = q();
        let ids: Vec<u64> = q.jobs().map(|j| j.id).collect();
        // From one, not zero: `Files1` and `History1.Undo` answer with the
        // job id or `0` for "already done", so zero has to mean "not a job".
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(q.next_runnable(), Some(1));
    }

    #[test]
    fn next_runnable_skips_everything_that_is_not_queued() {
        let mut q = q();
        q.set_state(1, JobState::Paused);
        assert_eq!(q.next_runnable(), Some(2));
        q.set_state(2, JobState::Done);
        assert_eq!(q.next_runnable(), None);
    }

    #[test]
    fn set_state_reports_a_missing_job_rather_than_succeeding() {
        let mut q = q();
        assert!(q.set_state(1, JobState::Done));
        assert!(!q.set_state(99, JobState::Done));
        // Zero is not a job and never will be — it is the wire's word for
        // "already done", so asking about it must not find one.
        assert!(!q.set_state(0, JobState::Done));
    }

    #[test]
    fn a_failure_is_only_final_once_the_attempts_run_out() {
        let mut q = q();
        let fail = |q: &mut Queue| {
            q.set_state(
                1,
                JobState::Failed {
                    reason: "connection reset".into(),
                },
            );
        };

        // A job that has not failed at all is not waiting for a retry — the
        // question only means anything about a failure.
        assert!(!q.get(1).unwrap().will_be_retried());
        q.set_state(1, JobState::Running);
        assert!(!q.get(1).unwrap().will_be_retried());

        for _ in 1..MAX_ATTEMPTS {
            q.bump_attempts(1);
            fail(&mut q);
            assert!(
                q.get(1).unwrap().will_be_retried(),
                "the engine still intends another try at attempt {}",
                q.get(1).unwrap().attempts
            );
        }
        // The last one. A client summarising the run reads this as "lost",
        // and until it flips there is nothing to report.
        q.bump_attempts(1);
        fail(&mut q);
        assert_eq!(q.get(1).unwrap().attempts, MAX_ATTEMPTS);
        assert!(!q.get(1).unwrap().will_be_retried());
    }

    #[test]
    fn giving_up_means_the_engine_will_not_pick_it_back_up() {
        let mut q = q();
        q.give_up(1, "copied, but the original is still there".into());
        let job = q.get(1).unwrap();
        assert!(matches!(job.state, JobState::Failed { .. }));
        assert!(
            !job.will_be_retried(),
            "a failure retrying cannot fix must not be requeued — unbumped \
             attempts and no backoff deadline is a tight loop, not a slow one"
        );
        // And a person who has since fixed whatever it was can still ask.
        assert!(q.reset_attempts(1));
        assert!(q.get(1).unwrap().will_be_retried());
    }

    #[test]
    fn a_job_that_stops_running_stops_having_a_speed() {
        let mut q = q();
        q.set_state(1, JobState::Running);
        q.set_rate(1, Some(8_100_000));
        assert_eq!(q.get(1).unwrap().bytes_per_second, Some(8_100_000));

        // Paused, and therefore not moving. A row that kept the rate would be
        // drawing a live transfer and counting down an ETA for something the
        // user has explicitly stopped.
        q.set_state(1, JobState::Paused);
        assert_eq!(q.get(1).unwrap().bytes_per_second, None);

        // The same must hold for every other way out of Running, because the
        // clearing lives in `set_state` and not at the call sites.
        for state in [
            JobState::Done,
            JobState::Queued,
            JobState::Failed {
                reason: "connection reset".into(),
            },
        ] {
            q.set_state(1, JobState::Running);
            q.set_rate(1, Some(8_100_000));
            q.set_state(1, state);
            assert_eq!(q.get(1).unwrap().bytes_per_second, None);
        }
    }

    #[test]
    fn a_speed_does_not_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut before = q();
        before.set_state(1, JobState::Running);
        before.set_progress(1, 4096, Some(8192));
        before.set_rate(1, Some(8_100_000));
        before.save(&path).unwrap();

        // The byte count is a resume point and must come back; the speed is a
        // measurement of something that is no longer happening and must not.
        // The queue file is checked directly as well, so this stays a test of
        // what is written rather than only of what is read.
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("bytes_per_second"),
            "a rate has no business in the queue file"
        );
        let after = Queue::load(&path).unwrap();
        assert_eq!(after.get(1).unwrap().bytes_done, 4096);
        assert_eq!(after.get(1).unwrap().bytes_per_second, None);
    }

    #[test]
    fn clear_finished_keeps_everything_still_pending() {
        let mut q = q();
        q.set_state(1, JobState::Done);
        q.set_state(
            2,
            JobState::Failed {
                reason: "connection reset".into(),
            },
        );
        assert_eq!(q.clear_finished(), 1);
        assert_eq!(q.len(), 1);
        assert_eq!(q.pending(), 1);
    }

    #[test]
    fn a_round_trip_through_disk_preserves_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut before = q();
        before.set_progress(1, 4096, Some(8192));
        before.save(&path).unwrap();

        let after = Queue::load(&path).unwrap();
        assert_eq!(after.len(), 2);
        let job = after.get(1).unwrap();
        assert_eq!(job.bytes_done, 4096);
        assert_eq!(job.bytes_total, Some(8192));
    }

    #[test]
    fn a_job_left_running_by_a_crash_comes_back_queued_with_its_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut before = q();
        before.set_state(1, JobState::Running);
        before.set_progress(1, 1_000_000, Some(2_400_000));
        before.save(&path).unwrap();

        let after = Queue::load(&path).unwrap();
        let job = after.get(1).unwrap();
        // Requeued, so it will be picked up again...
        assert_eq!(job.state, JobState::Queued);
        // ...but from where it stopped, which is what makes resume possible.
        assert_eq!(job.bytes_done, 1_000_000);
    }

    #[test]
    fn attempts_survive_being_requeued_for_a_retry() {
        let mut q = q();
        assert_eq!(q.bump_attempts(1), 1);
        q.set_state(
            1,
            JobState::Failed {
                reason: "connection reset".into(),
            },
        );
        // The retry path moves it back to Queued; the count must not reset, or the
        // job retries for ever and never reaches the give-up threshold.
        q.set_state(1, JobState::Queued);
        assert_eq!(q.bump_attempts(1), 2);
    }

    #[test]
    fn a_missing_queue_file_is_an_empty_queue_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::load(&dir.path().join("absent.json")).unwrap();
        assert!(q.is_empty());
    }

    #[test]
    fn a_corrupt_queue_file_is_reported_rather_than_silently_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        std::fs::write(&path, b"{ this is not json").unwrap();
        assert!(matches!(Queue::load(&path), Err(LoadError::Parse(_))));
    }

    #[test]
    fn ids_never_collide_after_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        q().save(&path).unwrap();
        let mut after = Queue::load(&path).unwrap();
        let id = after.enqueue(
            Direction::Upload,
            "prod".into(),
            PathBuf::from("/tmp/c"),
            "/srv/c".into(),
        );
        assert_eq!(id, 3);
        assert!(after.get(1).is_some(), "existing job was overwritten");
    }

    #[test]
    fn saving_leaves_no_temp_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        q().save(&path).unwrap();
        let stray: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(stray.is_empty(), "temp file left behind: {stray:?}");
    }

    #[test]
    fn no_job_is_ever_numbered_zero() {
        // Zero is the answer `Files1` and `History1.Undo` give for "it was
        // already done, there is nothing to watch". A real job with that id
        // made the very first delete of a session report itself finished while
        // it sat queued.
        let mut q = Queue::new();
        let first = q.enqueue_op(Op::Delete, "prod".into(), PathBuf::new(), "/srv/a".into());
        assert_eq!(first, 1);
        assert_ne!(first, 0, "zero means \"not a job\"");
    }

    #[test]
    fn a_queue_file_that_still_numbers_from_zero_keeps_its_jobs() {
        // Files written before ids started at one exist. The job keeps the id
        // it has — renumbering it would break a window watching for it — and
        // only the *next* id is pulled up past zero.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        std::fs::write(
            &path,
            r#"{"jobs":{"0":{"id":0,"direction":"upload","local":"/l","remote":"/r",
               "host":"h","state":{"state":"queued"},"bytes_done":0,"bytes_total":null,
               "attempts":0}},"next_id":1}"#,
        )
        .unwrap();

        let mut q = Queue::load(&path).expect("it still loads");
        assert!(q.get(0).is_some(), "the existing job keeps its id");
        assert_eq!(
            q.enqueue(Direction::Upload, "h".into(), "/l".into(), "/r".into()),
            1,
            "and nothing new collides with it"
        );
    }

    // ---- the older queue file ----------------------------------------------

    #[test]
    fn a_queue_file_from_before_jobs_could_do_anything_but_transfer_still_loads() {
        // The queue file is somebody's pending work. Failing to parse it would
        // lose a queue of transfers on upgrade, which is the same surprise as
        // losing it in a crash — and the crash is the thing this file exists to
        // survive.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        std::fs::write(
            &path,
            r#"{
              "jobs": {
                "0": {
                  "id": 0,
                  "direction": "upload",
                  "local": "/home/u/app.js",
                  "remote": "/srv/app.js",
                  "host": "prod",
                  "state": {"state": "queued"},
                  "bytes_done": 1024,
                  "bytes_total": 4096,
                  "attempts": 2
                }
              },
              "next_id": 1
            }"#,
        )
        .unwrap();

        let q = Queue::load(&path).expect("an old queue file still loads");
        let job = q.get(0).expect("the job survived");
        assert_eq!(
            job.op,
            Op::Transfer {
                direction: Direction::Upload,
                and_remove_source: false,
                only_if_unchanged: None,
            },
            "the top-level direction becomes the op it always meant, and a job \
             from before moves existed is not one"
        );
        assert_eq!(job.bytes_done, 1024, "and its resume point comes with it");
        assert_eq!(job.attempts, 2);
        assert_eq!(job.subject(), "/home/u/app.js");
    }

    #[test]
    fn a_queue_file_is_written_in_the_current_shape_only() {
        // One shape on disk. Writing both would mean two fields that can
        // disagree, and the older reader is the one that would believe the
        // wrong one.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut q = Queue::new();
        q.enqueue_op(Op::Delete, "prod".into(), PathBuf::new(), "/srv/a".into());
        q.save(&path).unwrap();

        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains(r#""op": "delete""#), "{body}");
        assert!(
            !body.contains(r#""direction""#),
            "a delete has no direction to write: {body}"
        );
        assert_eq!(Queue::load(&path).unwrap().get(1).unwrap().op, Op::Delete);
    }

    #[test]
    fn two_transfers_may_run_together_but_a_removal_waits_for_everything_ahead() {
        // A move queues the removal of its source folder behind the transfers
        // out of it. With one worker that order held by itself; with several
        // it has to be a rule, or the rmdir starts while the folder is still
        // full and fails through five backoffs.
        let mut q = q();
        let rmdir = q.enqueue_op(
            Op::RemoveDir {
                side: crate::journal::Side::Local,
            },
            "prod".into(),
            PathBuf::from("/tmp/tree"),
            String::new(),
        );
        assert_eq!(q.claim_next(), Some(1));
        assert_eq!(
            q.claim_next(),
            Some(2),
            "transfers do not wait for each other"
        );
        assert_eq!(q.claim_next(), None, "the removal waits for both");
        q.set_state(1, JobState::Done);
        assert_eq!(q.claim_next(), None, "one of the two is still running");
        q.set_state(2, JobState::Done);
        assert_eq!(q.claim_next(), Some(rmdir));
        assert_eq!(
            q.get(rmdir).unwrap().state,
            JobState::Running,
            "claimed is running"
        );
    }

    #[test]
    fn a_paused_or_backing_off_job_ahead_holds_nothing_up_as_it_never_did() {
        // The serial engine walked past a paused job and past one waiting out
        // its backoff, and started whatever was next. Two e2e tests depend on
        // that: a rename queued to undo a failed one, and the operations
        // queued behind a folder that refuses to go. The rule is "after the
        // jobs ahead have been attempted", not "after they have succeeded".
        let mut q = q();
        let del = q.enqueue_op(Op::Delete, "prod".into(), PathBuf::new(), "/srv/a".into());
        q.set_state(1, JobState::Paused);
        q.set_state(
            2,
            JobState::Failed {
                reason: "reset".into(),
            },
        );
        assert!(q.get(2).unwrap().will_be_retried(), "a retry is coming");
        assert_eq!(q.claim_next(), Some(del));
    }

    #[test]
    fn a_queued_job_ahead_holds_an_operation_and_a_transfer_behind_it_still_goes() {
        // A single worker that has just claimed the first transfer leaves the
        // second one queued; the delete behind both must wait for it — that
        // second transfer might be the upload the delete is meant to follow —
        // while a transfer queued behind the delete is free to go.
        let mut q = q();
        let del = q.enqueue_op(Op::Delete, "prod".into(), PathBuf::new(), "/srv/a".into());
        let later = q.enqueue(
            Direction::Upload,
            "prod".into(),
            PathBuf::from("/tmp/c.js"),
            "/srv/c.js".into(),
        );
        assert_eq!(q.claim_next(), Some(1));
        assert_eq!(q.claim_next(), Some(2));
        assert_eq!(q.claim_next(), Some(later), "transfers are not held");
        assert_eq!(q.claim_next(), None, "the delete waits for 1 and 2");
        q.set_state(1, JobState::Done);
        q.set_state(2, JobState::Done);
        q.set_state(later, JobState::Done);
        assert_eq!(q.claim_next(), Some(del));
    }

    #[test]
    fn two_operations_in_a_row_keep_their_order() {
        // The second waits for the first, because the first being claimed
        // makes it running — a `make_dir` and the `remove_dir` queued after
        // it must not race each other either.
        let mut q = Queue::new();
        let mk = q.enqueue_op(Op::MakeDir, "prod".into(), PathBuf::new(), "/srv/v2".into());
        let rm = q.enqueue_op(
            Op::RemoveDir {
                side: crate::journal::Side::Remote,
            },
            "prod".into(),
            PathBuf::new(),
            "/srv/v2".into(),
        );
        assert_eq!(q.claim_next(), Some(mk));
        assert_eq!(q.claim_next(), None);
        q.set_state(mk, JobState::Done);
        assert_eq!(q.claim_next(), Some(rm));
    }

    #[test]
    fn the_jobs_that_move_no_bytes_still_queue_and_still_count_as_pending() {
        // They share the queue with transfers so they share retries and
        // cancellation. If they did not count as pending, cancel-all would walk
        // past a delete that was about to run.
        let mut q = Queue::new();
        let del = q.enqueue_op(Op::Delete, "prod".into(), PathBuf::new(), "/srv/a".into());
        let mkdir = q.enqueue_op(Op::MakeDir, "prod".into(), PathBuf::new(), "/srv/v2".into());
        assert_eq!(q.pending(), 2);
        assert_eq!(q.next_runnable(), Some(del));
        assert_eq!(q.get(mkdir).unwrap().op.direction(), None);
        assert_eq!(q.cancel_pending(), 2);
    }

    #[test]
    fn a_finished_job_cannot_be_paused_or_resumed_into_running_again() {
        // A Pause that arrived just after the job finished turned Done into
        // Paused, and the Resume the row then offered ran it a second time.
        let mut q = Queue::new();
        let id = q.enqueue(Direction::Upload, "h".into(), "/l".into(), "/r".into());
        q.set_state(id, JobState::Done);
        assert!(q.ask(id, Ask::Pause).is_err());
        assert!(q.ask(id, Ask::Resume).is_err());
        assert!(q.ask(id, Ask::Retry).is_err());
        assert_eq!(q.get(id).unwrap().state, JobState::Done);
        assert!(q.ask(9999, Ask::Pause).is_err(), "no such job");
    }

    #[test]
    fn pause_resume_and_retry_go_where_they_say() {
        let mut q = Queue::new();
        let id = q.enqueue(Direction::Upload, "h".into(), "/l".into(), "/r".into());
        q.set_state(id, JobState::Running);
        assert_eq!(q.ask(id, Ask::Pause), Ok(true));
        assert_eq!(q.get(id).unwrap().state, JobState::Paused);
        assert_eq!(
            q.ask(id, Ask::Pause),
            Ok(false),
            "a second click is not an error"
        );
        assert_eq!(q.ask(id, Ask::Resume), Ok(true));
        assert_eq!(q.get(id).unwrap().state, JobState::Queued);
        assert_eq!(q.ask(id, Ask::Resume), Ok(false));

        q.bump_attempts(id);
        q.set_state(id, JobState::Failed { reason: "x".into() });
        assert!(
            q.ask(id, Ask::Resume).is_err(),
            "a failure is retried, not resumed"
        );
        assert_eq!(q.ask(id, Ask::Retry), Ok(true));
        assert_eq!(q.get(id).unwrap().state, JobState::Queued);
        assert_eq!(
            q.get(id).unwrap().attempts,
            0,
            "a manual retry starts the count again"
        );

        q.set_state(id, JobState::Failed { reason: "x".into() });
        assert_eq!(
            q.ask(id, Ask::Pause),
            Ok(true),
            "pausing stops the automatic retries"
        );
    }
}
