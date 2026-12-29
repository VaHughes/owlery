// SPDX-License-Identifier: GPL-3.0-or-later

//! The D-Bus surface the UI talks to.
//!
//! Everything about a transfer lives here rather than in the window, because the
//! window is allowed to close. The interface is deliberately small: the UI asks for
//! work and observes state, and never owns either.

use crate::queue::{Direction, Job, JobState, Queue};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use zbus::object_server::SignalEmitter;
use zbus::{fdo, interface, Type};

/// A job as it crosses the bus.
///
/// Deliberately not the internal [`Job`]: the wire format is a compatibility promise
/// to every client, and the internal type must stay free to change. Flattened to
/// primitives so the signature stays readable in `busctl introspect`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Type)]
pub struct JobView {
    pub id: u64,
    pub direction: String,
    pub host: String,
    pub local: String,
    pub remote: String,
    pub state: String,
    pub detail: String,
    pub bytes_done: u64,
    /// Zero when unknown — D-Bus has no natural option type, and a client that shows
    /// "0 of 0" is easier to spot than one that silently treats absent as complete.
    pub bytes_total: u64,
    /// Measured speed, in bytes per second. Zero when there is nothing to say:
    /// the job is not running, or it is and has not been for long enough yet.
    ///
    /// The same zero-for-absent compromise as `bytes_total`, and it costs less
    /// here — "0 B/s" and "we do not know" both mean *do not draw a speed*,
    /// whereas a zero total drawn as a denominator is a full bar for a transfer
    /// that has not started. A client still has to know not to print it.
    ///
    /// Speed and no ETA, on purpose. An ETA is remaining bytes over this, which
    /// the client can do; sending both would be two numbers on the wire that can
    /// disagree, and the one that disagreed would be the one being watched.
    pub bytes_per_second: u64,
    /// Whether the daemon intends to try this job again.
    ///
    /// Only ever true alongside `state: "failed"`, and it is what makes that
    /// state readable: a job between backoffs and a job the daemon has given up
    /// on are the same word on the wire, and they mean opposite things to
    /// anyone summarising what a run came to. The retry policy stays the
    /// daemon's — see `queue::Job::will_be_retried` — because a client that
    /// worked it out from the attempt count would be holding a copy of a rule
    /// it does not own.
    pub will_retry: bool,
    /// What this job is doing, in a word: `upload`, `download`, `delete`,
    /// `rename`, `new folder`.
    ///
    /// A separate field from `direction` rather than more values crammed into
    /// it, because they answer different questions and only one of them applies
    /// to every job.
    pub op: String,
    /// The path this job is about, whichever side that is on. Saves every
    /// client re-deriving "a download is about its local path and everything
    /// else is about its remote one", differently.
    pub target: String,
}

// Keep Queue1's tuple and state words compatible with existing clients.
const REVIEW_REQUIRED: &str = "Review required. ";

const FINISHING: &str = "Waiting for the final request to finish";

impl JobView {
    #[must_use]
    pub fn finishing(&self) -> bool {
        self.state == "running" && self.detail == FINISHING
    }

    #[must_use]
    pub fn needs_review(&self) -> bool {
        self.state == "failed" && !self.will_retry && self.detail.starts_with(REVIEW_REQUIRED)
    }
}

impl From<&Job> for JobView {
    fn from(j: &Job) -> Self {
        let (state, detail) = match &j.state {
            JobState::Queued => ("queued", String::new()),
            JobState::Running if j.finishing() => ("running", FINISHING.to_owned()),
            JobState::Running => ("running", String::new()),
            JobState::Paused => ("paused", String::new()),
            JobState::Done => ("done", String::new()),
            JobState::Failed { reason } if j.dispatched => {
                ("failed", format!("{REVIEW_REQUIRED}{reason}"))
            }
            JobState::Failed { reason } if j.will_be_retried() => {
                ("failed", format!("{reason} (attempt {})", j.attempts))
            }
            // give_up exhausts the retry budget even on a first refusal.
            JobState::Failed { reason } => ("failed", reason.clone()),
        };
        Self {
            id: j.id,
            // Empty for the jobs that move no bytes, rather than a word picked
            // to fill the field: a client that drew an arrow on a delete would
            // be saying something about direction that is not true of it.
            direction: match j.op.direction() {
                Some(Direction::Upload) => "upload".into(),
                Some(Direction::Download) => "download".into(),
                None => String::new(),
            },
            op: j.op.verb().to_owned(),
            target: j.subject(),
            host: j.host.clone(),
            local: j.local.to_string_lossy().into_owned(),
            remote: j.remote.clone(),
            state: state.to_owned(),
            detail,
            bytes_done: j.bytes_done,
            bytes_total: j.bytes_total.unwrap_or(0),
            bytes_per_second: j.bytes_per_second.unwrap_or(0),
            will_retry: j.will_be_retried(),
        }
    }
}

pub struct QueueService {
    queue: Arc<Mutex<Queue>>,
    path: PathBuf,
    /// Poked whenever the queue gains work, so the engine starts immediately
    /// instead of waiting for its next poll.
    wake: Arc<tokio::sync::Notify>,
    /// Poked after every mutation so the bus layer emits `QueueChanged`.
    /// Shared with the engine, which changes the same queue from the other side.
    announce: Arc<tokio::sync::Notify>,
}

impl QueueService {
    pub fn new(
        queue: Arc<Mutex<Queue>>,
        path: PathBuf,
        wake: Arc<tokio::sync::Notify>,
        announce: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            queue,
            path,
            wake,
            announce,
        }
    }

    /// A reviewed free destination stays a precondition until commit, even
    /// across pause and restart. Older clients still send the two original
    /// directions. An older daemon refuses the new spellings safely.
    async fn add_transfer(
        &self,
        request: &str,
        host: &str,
        local: &str,
        remote: &str,
        and_remove_source: bool,
    ) -> fdo::Result<u64> {
        check_address(host)?;
        let (direction, guard) = match request {
            "upload" => (Direction::Upload, None),
            "download" => (Direction::Download, None),
            "download-new" => (Direction::Download, Some(crate::automation::EXPECT_ABSENT)),
            "upload-new" => {
                let guard = if matches!(owlery_transport::FtpAddress::parse(host), Ok(Some(_))) {
                    crate::queue::FTP_INTERACTIVE_ADD
                } else {
                    crate::automation::EXPECT_ABSENT
                };
                (Direction::Upload, Some(guard))
            }
            _ => {
                return Err(fdo::Error::InvalidArgs(
                    "Use upload or download, with an optional -new suffix for a free destination."
                        .into(),
                ))
            }
        };
        let mut queue = self.queue.lock().await;
        let id = queue.enqueue_op(
            crate::queue::Op::Transfer {
                direction,
                and_remove_source,
                only_if_unchanged: guard.map(str::to_owned),
            },
            host.to_owned(),
            PathBuf::from(local),
            remote.to_owned(),
        );
        self.persist_new(&mut queue, id).await?;
        self.wake.notify_waiters();
        tracing::info!(id, host, request, and_remove_source, "enqueued");
        Ok(id)
    }

    /// Persist immediately after every mutation.
    ///
    /// Batching would be faster and wrong: the crash we are defending against is
    /// unannounced, so there is no moment at which it is safe to be behind. A failed
    /// write is surfaced to the caller rather than logged and swallowed — a queue the
    /// user believes is durable but is not is worse than an error.
    /// Persist immediately, then announce.
    ///
    /// Every mutating method goes through here, which is what makes
    /// `QueueChanged` trustworthy: there is no path that changes the queue and
    /// forgets to say so. Announcing only after a successful save is deliberate
    /// — a client that re-`list()`s on a change it was told about should never
    /// be reading state the daemon failed to write down.
    async fn persist(&self, queue: &Queue) -> fdo::Result<()> {
        queue
            .save(&self.path)
            .map_err(|e| fdo::Error::IOError(format!("could not save the queue: {e}")))?;
        self.announce.notify_one();
        Ok(())
    }

    /// Persist a job just added, or take it back out.
    ///
    /// An enqueue that failed to save used to leave the job in memory, where
    /// the engine ran it within a second, while telling the caller it had
    /// failed — so a client that retried got two (2026-12-09).
    async fn persist_new(&self, queue: &mut Queue, id: u64) -> fdo::Result<()> {
        if let Err(e) = self.persist(queue).await {
            queue.remove(id);
            return Err(e);
        }
        Ok(())
    }
}

#[interface(name = "io.owlery.Queue1")]
impl QueueService {
    /// Add a transfer. Returns its id.
    ///
    /// `host` is an ssh_config alias, not a hostname — resolving it is ssh(1)'s job,
    /// which is why ProxyJump and IdentityFile work without Owlery parsing anything.
    async fn enqueue(
        &mut self,
        direction: &str,
        host: &str,
        local: &str,
        remote: &str,
    ) -> fdo::Result<u64> {
        self.add_transfer(direction, host, local, remote, false)
            .await
    }

    /// Add a **move**: the same transfer, and the source removed once the far
    /// end is committed. Returns its id.
    ///
    /// A separate method rather than a flag on `Enqueue`, so that a client
    /// which only knows how to copy cannot accidentally ask for a delete by
    /// passing the wrong argument. The daemon does the removal itself, after
    /// the rename that commits the destination — a move whose second half
    /// lived in the window would lose the source if the window closed between
    /// the halves.
    async fn enqueue_move(
        &mut self,
        direction: &str,
        host: &str,
        local: &str,
        remote: &str,
    ) -> fdo::Result<u64> {
        self.add_transfer(direction, host, local, remote, true)
            .await
    }

    /// Remove an empty directory once the jobs ahead of it have run.
    ///
    /// The queued form of `Files1.RemoveDir`, and the reason it exists is
    /// ordering: a move has to take its source folders away *after* their
    /// contents have gone, and on the local side `Files1` would do it
    /// immediately — while the transfers were still running, on a directory
    /// that is not empty yet.
    async fn enqueue_remove_dir(&mut self, side: &str, host: &str, path: &str) -> fdo::Result<u64> {
        check_address(host)?;
        let side = side_of(side)?;
        let (local, remote) = match side {
            crate::journal::Side::Local => (PathBuf::from(path), String::new()),
            crate::journal::Side::Remote => (PathBuf::new(), path.to_owned()),
        };
        let mut queue = self.queue.lock().await;
        let id = queue.enqueue_op(
            crate::queue::Op::RemoveDir { side },
            host.to_owned(),
            local,
            remote,
        );
        self.persist_new(&mut queue, id).await?;
        self.wake.notify_waiters();
        tracing::info!(id, path, "enqueued a directory removal");
        Ok(id)
    }

    /// Every job the daemon knows about, in queue order.
    async fn list(&self) -> Vec<JobView> {
        self.queue.lock().await.jobs().map(JobView::from).collect()
    }

    async fn pause(&mut self, id: u64) -> fdo::Result<()> {
        self.ask(id, crate::queue::Ask::Pause).await
    }

    async fn resume(&mut self, id: u64) -> fdo::Result<()> {
        self.ask(id, crate::queue::Ask::Resume).await
    }

    /// Put a failed job back in the queue, and forgive its failures.
    ///
    /// Distinct from `resume`, which only changes state: a manual retry is the
    /// user asserting that something has changed — the server is back, the disk
    /// has room — so the attempt count starts again. Without that, a job that
    /// had already exhausted `MAX_ATTEMPTS` would be retried once and then give
    /// up immediately, which looks from the outside like the button not working.
    async fn retry(&mut self, id: u64) -> fdo::Result<()> {
        self.ask(id, crate::queue::Ask::Retry).await
    }

    /// Remove every job that is not finished, and say how many went.
    ///
    /// Atomic here rather than a loop of `cancel` in the client: a client
    /// cancelling forty jobs one at a time races the engine starting the
    /// forty-first, and would leave the user watching a transfer they thought
    /// they had stopped.
    ///
    /// A final request already sent cannot be taken back. Those rows stay
    /// until the reply arrives. Pause keeps private partial files for resume,
    /// while Cancel schedules them for cleanup.
    async fn cancel_all(&mut self) -> fdo::Result<u32> {
        let mut queue = self.queue.lock().await;
        let n = queue.cancel_pending();
        self.persist(&queue).await?;
        tracing::info!(cancelled = n, "cancelled all pending jobs");
        Ok(n as u32)
    }

    /// Remove a job outright. Pausing is the reversible operation; this is not.
    async fn cancel(&mut self, id: u64) -> fdo::Result<()> {
        self.cancel_job(id, false).await
    }

    /// A caller interrupting its wait must never clear a result or dismiss
    /// a review notice that arrived since it last polled the queue.
    async fn cancel_pending(&mut self, id: u64) -> fdo::Result<()> {
        self.cancel_job(id, true).await
    }

    /// Drop completed jobs. Never automatic — a transfer that disappeared on its own
    /// is indistinguishable from one that never ran.
    async fn clear_finished(&mut self) -> fdo::Result<u32> {
        let mut queue = self.queue.lock().await;
        let n = queue.clear_finished();
        self.persist(&queue).await?;
        Ok(n as u32)
    }

    /// How many jobs still have work left. The number the window shows when it has
    /// nothing else to say.
    #[zbus(property)]
    async fn pending(&self) -> u32 {
        self.queue.lock().await.pending() as u32
    }

    /// Emitted whenever the queue changes, so a client can re-`list()` rather than
    /// polling. Coarse on purpose: a queue is small, and a signal per byte would cost
    /// more than the refresh it saves — during a transfer it fires at the engine's
    /// progress cadence, four times a second, not per chunk.
    ///
    /// Emitted by `main`, which owns the connection; the queue's two writers (this
    /// interface and the engine) both poke a shared `Notify` after they persist.
    #[zbus(signal)]
    pub async fn queue_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

impl QueueService {
    async fn cancel_job(&self, id: u64, pending_only: bool) -> fdo::Result<()> {
        let mut queue = self.queue.lock().await;
        let job = queue
            .get(id)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("no job with id {id}")))?;
        if job.finishing() {
            return Err(fdo::Error::Failed("The final request has already started. Wait for the result and check the destination.".into()));
        }
        if pending_only
            && (job.state == JobState::Done
                || matches!(job.state, JobState::Failed { .. }) && !job.will_be_retried())
        {
            return Err(fdo::Error::Failed(
                "This job already stopped. Check Transfers and History for the result.".into(),
            ));
        }
        queue.remove(id);
        self.persist(&queue).await
    }

    async fn ask(&self, id: u64, ask: crate::queue::Ask) -> fdo::Result<()> {
        let mut queue = self.queue.lock().await;
        let changed = queue.ask(id, ask).map_err(fdo::Error::InvalidArgs)?;
        if changed {
            self.persist(&queue).await?;
        }
        drop(queue);
        self.wake.notify_waiters();
        Ok(())
    }
}

/// A journal entry as it crosses the bus.
///
/// Flattened to primitives for the same reason [`JobView`] is: the wire format
/// is a promise to every client, and the internal type must stay free to change.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Type)]
pub struct OperationView {
    pub id: u64,
    /// Unix seconds. Formatting is the reader's business.
    pub at: u64,
    /// `upload`, `download`, `delete`, `remove folder`, `rename` or
    /// `new folder`. What the operation *was*, which is the first thing a
    /// history line has to say.
    pub kind: String,
    /// `upload` or `download` for a transfer, empty for everything else —
    /// nothing moved, so there is no way for it to have gone.
    pub direction: String,
    pub host: String,
    /// The thing that changed: where a transfer landed, what was deleted, the
    /// new name of a rename.
    pub path: String,
    /// The other end — where a transfer came from, or the previous name of a
    /// rename. Empty when the operation has no other end.
    pub from: String,
    pub bytes: u64,
    pub state: String,
    pub detail: String,
    /// Whether the previous version is **still on disk**, so this can be put
    /// back right now.
    ///
    /// Not merely "a snapshot id was recorded": pruning deletes kept versions
    /// past their age even when the journal still names them, so the recorded id
    /// outlives the file. Reporting the id's existence put an Undo button on
    /// rows where pressing it could only ever fail.
    pub undoable: bool,
}

impl OperationView {
    /// Recovery after a lost reply is available only if the daemon still
    /// has a copy and the restore is guarded against a new destination.
    #[must_use]
    pub fn can_restore(&self) -> bool {
        self.undoable
            && (self.state == "done"
                || (self.state == "failed" && self.detail.starts_with(REVIEW_REQUIRED)))
    }
}

impl From<&crate::journal::Entry> for OperationView {
    fn from(e: &crate::journal::Entry) -> Self {
        let (state, detail) = match &e.outcome {
            crate::journal::Outcome::Done => ("done", String::new()),
            crate::journal::Outcome::Failed { reason } => ("failed", reason.clone()),
            crate::journal::Outcome::Unconfirmed { reason } => {
                ("failed", format!("{REVIEW_REQUIRED}{reason}"))
            }
        };
        use crate::journal::{Direction, Kind};
        Self {
            id: e.id,
            at: e.at,
            kind: match e.kind {
                Kind::Transfer => match e.direction() {
                    Some(Direction::Upload) => "upload",
                    _ => "download",
                },
                Kind::Delete => "delete",
                Kind::Move => "move",
                Kind::RemoveFolder => "remove folder",
                Kind::Rename => "rename",
                Kind::NewFolder => "new folder",
            }
            .to_owned(),
            direction: match e.direction() {
                Some(Direction::Upload) => "upload".into(),
                Some(Direction::Download) => "download".into(),
                None => String::new(),
            },
            host: e.host.clone(),
            path: e.path.clone(),
            from: e.from.clone().unwrap_or_default(),
            bytes: e.bytes,
            state: state.to_owned(),
            detail,
            undoable: e.is_undoable(),
        }
    }
}

/// The history half of the daemon's D-Bus surface.
///
/// Separate interface again: what happened is a different question from what is
/// happening, and a client that only wants one should not have to know the other
/// exists.
pub struct HistoryService {
    access: Option<crate::remote_access::Access>,
    journal: Arc<Mutex<crate::journal::Journal>>,
    snapshots: crate::snapshot::Store,
    queue: Arc<Mutex<Queue>>,
    path: PathBuf,
    wake: Arc<tokio::sync::Notify>,
    announce: Arc<tokio::sync::Notify>,
}

impl HistoryService {
    #[must_use]
    pub fn new(
        journal: Arc<Mutex<crate::journal::Journal>>,
        snapshots: crate::snapshot::Store,
        queue: Arc<Mutex<Queue>>,
        path: PathBuf,
        wake: Arc<tokio::sync::Notify>,
        announce: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            access: None,
            journal,
            snapshots,
            queue,
            path,
            wake,
            announce,
        }
    }

    pub fn with_access(mut self, access: crate::remote_access::Access) -> Self {
        self.access = Some(access);
        self
    }

    /// Put a kept copy back over a local path, off the runtime.
    ///
    /// Off it because this copies up to the snapshot ceiling twice — the
    /// current file aside, then the kept one back — and doing that on a worker
    /// thread blocks every other task on it for seconds, including the queue
    /// the user is watching.
    async fn restore_locally(
        &self,
        entry: &crate::journal::Entry,
        snapshot: &str,
    ) -> fdo::Result<u64> {
        let store = self.snapshots.clone();
        let local = PathBuf::from(&entry.path);
        let snap = snapshot.to_owned();
        let target = local.clone();
        let free_only = entry.kind == crate::journal::Kind::Delete
            || matches!(entry.outcome, crate::journal::Outcome::Unconfirmed { .. });
        let (bytes, now_there) = tokio::task::spawn_blocking(move || {
            let limit = owlery_settings::Settings::current().keep_replaced_bytes();
            store.restore_and_keep(&snap, &target, limit, free_only)
        })
        .await
        .map_err(|e| fdo::Error::Failed(format!("the restore did not run: {e}")))?
        .map_err(fdo::Error::Failed)?;

        self.journal.lock().await.record(
            crate::journal::NewEntry::transfer(
                crate::journal::Side::Local,
                entry.host.clone(),
                entry.path.clone(),
                format!("kept version {snapshot}"),
            )
            .bytes(bytes)
            .keeping(now_there),
        );
        tracing::info!(path = %local.display(), "restored a kept version");
        Ok(0)
    }

    /// The queue, and the three things that go with writing to it.
    fn writer(&self) -> QueueWriter {
        QueueWriter {
            queue: Arc::clone(&self.queue),
            path: self.path.clone(),
            wake: Arc::clone(&self.wake),
            announce: Arc::clone(&self.announce),
        }
    }
}

#[interface(name = "io.owlery.History1")]
impl HistoryService {
    /// The most recent operations, newest first.
    async fn recent_operations(&self, limit: u32) -> Vec<OperationView> {
        let recent = self.journal.lock().await.recent(limit as usize);
        recent
            .iter()
            .map(|e| {
                let mut view = OperationView::from(e);
                // Ask the store, do not take the journal's word — but only for
                // the undos that *are* a restore. A pruned snapshot leaves its
                // id in the record for ever, and an Undo button that can only
                // fail is worse than no button.
                //
                // Requiring a kept version of everything was right while every
                // undo was one. It stopped being right the moment a rename
                // could be undone: nothing was copied aside because nothing
                // needed to be — the file is still there under the other name —
                // so the check turned "reversible for free" into "not
                // reversible at all".
                if let Some(crate::journal::Undo::Restore { snapshot }) = e.undo() {
                    view.undoable = self.snapshots.has(&snapshot);
                }
                view
            })
            .collect()
    }

    /// Retained versions describe the contents immediately BEFORE an operation.
    async fn file_versions(&self, side: &str, host: &str, path: &str) -> fdo::Result<String> {
        let side = match side {
            "local" => crate::journal::Side::Local,
            "remote" => crate::journal::Side::Remote,
            _ => {
                return Err(fdo::Error::InvalidArgs(
                    "side must be local or remote".into(),
                ))
            }
        };
        let versions: Vec<_> = self
            .journal
            .lock()
            .await
            .entries()
            .into_iter()
            .rev()
            .filter(|e| {
                e.side == side
                    && (side == crate::journal::Side::Local || e.host == host)
                    && e.path == path
            })
            .take(500)
            .map(|e| crate::history_detail::Version {
                operation: e.id,
                at: e.at,
                available: e.replaced.as_ref().is_some_and(|id| self.snapshots.has(id)),
                outcome: match e.outcome {
                    crate::journal::Outcome::Done => "done".into(),
                    crate::journal::Outcome::Failed { reason }
                    | crate::journal::Outcome::Unconfirmed { reason } => reason,
                },
            })
            .collect();
        serde_json::to_string(&versions).map_err(|e| fdo::Error::Failed(e.to_string()))
    }

    async fn versions_for_operation(&self, id: u64) -> fdo::Result<String> {
        let entry = self
            .journal
            .lock()
            .await
            .get(id)
            .ok_or_else(|| fdo::Error::InvalidArgs("No such operation.".into()))?;
        self.file_versions(
            if entry.side == crate::journal::Side::Local {
                "local"
            } else {
                "remote"
            },
            &entry.host,
            &entry.path,
        )
        .await
    }

    /// Compare a retained version with the current path; no writes to either.
    async fn diff_version(&self, id: u64) -> fdo::Result<String> {
        use crate::history_detail::{Difference, MAX_TEXT_BYTES};
        use std::io::Read;
        let entry = self
            .journal
            .lock()
            .await
            .get(id)
            .ok_or_else(|| fdo::Error::InvalidArgs("No such operation.".into()))?;
        let snapshot = entry
            .replaced
            .as_ref()
            .ok_or_else(|| fdo::Error::Failed("This operation has no kept version.".into()))?;
        let read = |path: &Path| -> Result<Vec<u8>, String> {
            let mut bytes = Vec::new();
            std::fs::File::open(path)
                .map_err(|e| e.to_string())?
                .take(MAX_TEXT_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() as u64 > MAX_TEXT_BYTES {
                return Err("Text comparison is limited to 256 KiB per version.".into());
            }
            Ok(bytes)
        };
        let old = read(&self.snapshots.path_of(snapshot)).map_err(fdo::Error::Failed)?;
        let current = if entry.side == crate::journal::Side::Local {
            read(Path::new(&entry.path)).map_err(fdo::Error::Failed)?
        } else {
            let access = self.access.as_ref().ok_or_else(|| {
                fdo::Error::Failed("Remote history access is unavailable.".into())
            })?;
            let mut transport = access.open(&entry.host).await.map_err(fdo::Error::Failed)?;
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                let size = transport
                    .size_of(&entry.path)
                    .await
                    .map_err(|e| fdo::Error::Failed(owlery_transport::plain(&e)))?;
                if size > MAX_TEXT_BYTES {
                    return Err(fdo::Error::Failed(
                        "Text comparison is limited to 256 KiB per version.".into(),
                    ));
                }
                let mut bytes = Vec::with_capacity(size as usize);
                let verified = transport
                    .read_checked(
                        &entry.path,
                        owlery_transport::ReadCheck::Inspect(&mut |chunk| {
                            bytes.extend_from_slice(chunk)
                        }),
                        size,
                        &mut |_| std::ops::ControlFlow::Continue(()),
                    )
                    .await
                    .map_err(|e| fdo::Error::Failed(owlery_transport::plain(&e)))?;
                if verified.is_none() {
                    return Err(fdo::Error::Failed(
                        "The server file changed during the comparison. Refresh and try again."
                            .into(),
                    ));
                }
                Ok(bytes)
            })
            .await
            .map_err(|_| {
                fdo::Error::Failed("The server did not answer within 30 seconds.".into())
            })??
        };
        let result = Difference {
            old_label: format!("Before operation {} ({})", entry.id, entry.at),
            new_label: format!("Current {}", entry.path),
            text: crate::history_detail::compare(&old, &current).map_err(fdo::Error::Failed)?,
        };
        serde_json::to_string(&result).map_err(|e| fdo::Error::Failed(e.to_string()))
    }

    /// Reverse operation `id`.
    ///
    /// Returns the queue job doing it, or `0` when it was finished immediately.
    /// The split is by *where*, not by what: anything on this machine is done
    /// here and now, and anything on the server is **queued**, because the
    /// daemon's connections live in the engine and the queue is how work
    /// reaches them. That is not a workaround — it means an undo gets the same
    /// progress, retries and resume as any other job, and is itself journalled,
    /// so undoing an undo works without a line of code that knows the word
    /// "redo".
    ///
    /// Restoring first keeps whatever is there now, or undo would be exactly
    /// the destructive act it exists to reverse.
    ///
    /// A restore does **not** create the directories it needs. If the folder a
    /// file lived in has since been removed, the restore fails and says so, and
    /// the user undoes the folder removal first — which is a line in the same
    /// list. Silently recreating a tree the user deleted on purpose would be a
    /// bigger surprise than an error.
    async fn undo(&self, id: u64) -> fdo::Result<u64> {
        use crate::journal::{Side, Undo};

        let entry = {
            let journal = self.journal.lock().await;
            journal
                .get(id)
                .ok_or_else(|| fdo::Error::InvalidArgs(format!("no operation {id}")))?
        };
        let Some(undo) = entry.undo() else {
            return Err(fdo::Error::InvalidArgs(format!(
                "operation {id} changed nothing that can be put back"
            )));
        };

        match undo {
            Undo::Restore { snapshot } => {
                if !self.snapshots.has(&snapshot) {
                    return Err(fdo::Error::Failed(
                        "that version is no longer kept — it may have been pruned".to_owned(),
                    ));
                }
                match entry.side {
                    Side::Local => self.restore_locally(&entry, &snapshot).await,
                    Side::Remote => {
                        // Undoing a delete or recovering an unconfirmed
                        // change must not replace a new file at that path.
                        let free_only = entry.kind == crate::journal::Kind::Delete
                            || matches!(entry.outcome, crate::journal::Outcome::Unconfirmed { .. });
                        let guard = free_only.then(|| {
                            if matches!(
                                owlery_transport::FtpAddress::parse(&entry.host),
                                Ok(Some(_))
                            ) {
                                crate::queue::FTP_INTERACTIVE_ADD.to_owned()
                            } else {
                                crate::automation::EXPECT_ABSENT.to_owned()
                            }
                        });
                        self.writer()
                            .enqueue(
                                crate::queue::Op::Transfer {
                                    direction: Direction::Upload,
                                    // A restore puts a kept copy back. The copy
                                    // stays in the store either way — pruning
                                    // owns its life, not this transfer.
                                    and_remove_source: false,
                                    only_if_unchanged: guard,
                                },
                                &entry.host,
                                self.snapshots.path_of(&snapshot),
                                &entry.path,
                            )
                            .await
                    }
                }
            }

            Undo::RenameBack { to } => match entry.side {
                Side::Local => {
                    let from = PathBuf::from(&entry.path);
                    let to_path = PathBuf::from(&to);
                    // The same refusal the transport makes, for the same
                    // reason: renaming back onto a name something else has
                    // taken since would destroy that something else.
                    rename_no_replace(&from, &to_path).map_err(|e| {
                        if e.kind() == std::io::ErrorKind::AlreadyExists {
                            fdo::Error::Failed(format!(
                                "{to} exists again, so putting the old name back would replace it"
                            ))
                        } else {
                            fdo::Error::IOError(format!("could not rename back: {e}"))
                        }
                    })?;
                    self.journal
                        .lock()
                        .await
                        .record(crate::journal::NewEntry::rename(
                            Side::Local,
                            entry.host.clone(),
                            entry.path.clone(),
                            to.clone(),
                        ));
                    tracing::info!(id, %to, "renamed back");
                    Ok(0)
                }
                Side::Remote => {
                    self.writer()
                        .enqueue(
                            crate::queue::Op::Rename { to: to.clone() },
                            &entry.host,
                            PathBuf::new(),
                            &entry.path,
                        )
                        .await
                }
            },

            Undo::RemoveDir => match entry.side {
                Side::Local => {
                    // `remove_dir`, never `remove_dir_all`: if the user has put
                    // something in it since, undoing the folder's creation must
                    // not take that with it.
                    std::fs::remove_dir(&entry.path).map_err(|e| {
                        fdo::Error::Failed(format!("could not remove {}: {e}", entry.path))
                    })?;
                    self.journal
                        .lock()
                        .await
                        .record(crate::journal::NewEntry::remove_folder(
                            Side::Local,
                            entry.host.clone(),
                            entry.path.clone(),
                        ));
                    Ok(0)
                }
                Side::Remote => {
                    self.writer()
                        .enqueue(
                            crate::queue::Op::RemoveDir { side: Side::Remote },
                            &entry.host,
                            PathBuf::new(),
                            &entry.path,
                        )
                        .await
                }
            },

            // Send it back. A move the other way, which is the same job the
            // engine already knows how to run — so undoing an undo works for
            // the same reason it does everywhere else here, without a line of
            // code that knows the word "redo".
            Undo::MoveBack { to } => {
                let (direction, local, remote) = match entry.side {
                    // It is here now, so putting it back means uploading it and
                    // removing this copy.
                    Side::Local => (Direction::Upload, PathBuf::from(&entry.path), to.clone()),
                    // It is on the server, so it comes back down.
                    Side::Remote => (Direction::Download, PathBuf::from(&to), entry.path.clone()),
                };
                self.writer()
                    .enqueue(
                        crate::queue::Op::Transfer {
                            direction,
                            and_remove_source: true,
                            only_if_unchanged: None,
                        },
                        &entry.host,
                        local,
                        &remote,
                    )
                    .await
            }

            Undo::MakeDir => match entry.side {
                Side::Local => {
                    std::fs::create_dir_all(&entry.path).map_err(|e| {
                        fdo::Error::Failed(format!("could not create {}: {e}", entry.path))
                    })?;
                    self.journal
                        .lock()
                        .await
                        .record(crate::journal::NewEntry::new_folder(
                            Side::Local,
                            entry.host.clone(),
                            entry.path.clone(),
                        ));
                    Ok(0)
                }
                Side::Remote => {
                    self.writer()
                        .enqueue(
                            crate::queue::Op::MakeDir,
                            &entry.host,
                            PathBuf::new(),
                            &entry.path,
                        )
                        .await
                }
            },
        }
    }

    /// How much disk the kept versions are using.
    ///
    /// Exposed because a feature that quietly grows on someone's disk is a
    /// feature they will eventually resent.
    async fn kept_bytes(&self) -> u64 {
        // A directory walk, so off the runtime like the rest of the store's IO.
        let store = self.snapshots.clone();
        tokio::task::spawn_blocking(move || store.size())
            .await
            .unwrap_or(0)
    }
}

/// The credential half of the daemon's D-Bus surface.
///
/// Changing what is *on* a machine, rather than moving bytes between two.
///
/// Delete, rename and new folder. A fourth interface rather than more methods
/// on the queue, because a client that only browses should not have to know how
/// to destroy something to be able to list a directory.
///
/// **The split is by side, and the reason is connections.** Anything local is
/// done here and now — it needs no session and finishes in microseconds, so
/// queueing it would buy nothing but a row that is already stale by the time it
/// is drawn. Anything remote is put on the queue, because that is where the
/// daemon's ssh sessions live, and it means a delete of four thousand files
/// gets the same progress, retry and cancel as a transfer of four thousand
/// files. Every method returns the queue job doing the work, or `0` when it was
/// finished immediately — the same contract [`HistoryService::undo`] already
/// has.
///
/// **Nothing here is recursive.** Deleting a directory means deleting what is
/// in it first, one job each, and the caller expands the tree — the same rule
/// as `transfer_plan`, for the same reason: one operation per file is what
/// makes progress, cancellation and *keeping what was deleted* work per item
/// rather than as one black box that either worked or lost an unknown amount.
pub struct FilesService {
    journal: Arc<Mutex<crate::journal::Journal>>,
    snapshots: crate::snapshot::Store,
    queue: Arc<Mutex<Queue>>,
    path: PathBuf,
    wake: Arc<tokio::sync::Notify>,
    announce: Arc<tokio::sync::Notify>,
}

impl FilesService {
    #[must_use]
    pub fn new(
        journal: Arc<Mutex<crate::journal::Journal>>,
        snapshots: crate::snapshot::Store,
        queue: Arc<Mutex<Queue>>,
        path: PathBuf,
        wake: Arc<tokio::sync::Notify>,
        announce: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            journal,
            snapshots,
            queue,
            path,
            wake,
            announce,
        }
    }

    fn writer(&self) -> QueueWriter {
        QueueWriter {
            queue: Arc::clone(&self.queue),
            path: self.path.clone(),
            wake: Arc::clone(&self.wake),
            announce: Arc::clone(&self.announce),
        }
    }
}

/// The queue plus the three things that have to happen when it changes.
///
/// A bundle rather than four arguments repeated at each call site, and shared
/// by the two interfaces that put work on the queue — the history's undo and
/// the file operations. The engine says the same thing about the same pairing
/// in `checkpoint`: persisting and announcing belong together, because the
/// moments worth telling a client about are exactly the moments the state
/// changed enough to persist. Two copies of that is one copy that will
/// eventually forget the `notify`, and a job that sits queued while nothing
/// wakes the engine looks exactly like a daemon that has hung.
pub struct QueueWriter {
    queue: Arc<Mutex<Queue>>,
    path: PathBuf,
    wake: Arc<tokio::sync::Notify>,
    announce: Arc<tokio::sync::Notify>,
}

impl QueueWriter {
    #[must_use]
    pub fn new(
        queue: Arc<Mutex<Queue>>,
        path: PathBuf,
        wake: Arc<tokio::sync::Notify>,
        announce: Arc<tokio::sync::Notify>,
    ) -> QueueWriter {
        QueueWriter {
            queue,
            path,
            wake,
            announce,
        }
    }

    /// Put a job on the queue, write it down, and tell everyone.
    pub async fn enqueue(
        &self,
        op: crate::queue::Op,
        host: &str,
        local: PathBuf,
        remote: &str,
    ) -> fdo::Result<u64> {
        check_address(host)?;
        let mut queue = self.queue.lock().await;
        let job = queue.enqueue_op(op, host.to_owned(), local, remote.to_owned());
        if let Err(e) = queue.save(&self.path) {
            // Taken back off, as `QueueService::persist_new` does: the caller
            // is told it failed, so it must not then run anyway — a delete
            // reported as failed that happens a second later (2026-12-09).
            queue.remove(job);
            return Err(fdo::Error::IOError(format!(
                "could not save the queue: {e}"
            )));
        }
        self.announce.notify_one();
        self.wake.notify_waiters();
        tracing::info!(job, remote, "queued");
        Ok(job)
    }
}

// Validate before a request can reach the queue, the journal or a log.
// A caller outside the GUI may have pasted a URL containing a password.
fn check_address(host: &str) -> fdo::Result<()> {
    owlery_transport::Target {
        host: host.to_owned(),
        config_file: None,
    }
    .canonical_host()
    .map(|_| ())
    .map_err(|e| fdo::Error::InvalidArgs(e.to_string()))
}

/// Which machine an operation acts on, off the wire.
fn side_of(side: &str) -> fdo::Result<crate::journal::Side> {
    match side {
        "local" => Ok(crate::journal::Side::Local),
        "remote" => Ok(crate::journal::Side::Remote),
        other => Err(fdo::Error::InvalidArgs(format!(
            "side must be \"local\" or \"remote\", got {other:?}"
        ))),
    }
}

#[interface(name = "io.owlery.Files1")]
impl FilesService {
    /// Delete one file. Returns the queue job, or `0` if it is already done.
    ///
    /// A copy is kept first, when it is small enough — which for a remote file
    /// means fetching it, and is why the remote case is a queued job with a
    /// progress bar rather than a call that returns. Above the ceiling nothing
    /// is kept and the journal records it as not undoable; the caller is
    /// expected to have said so before asking.
    async fn delete(&self, side: &str, host: &str, path: &str) -> fdo::Result<u64> {
        if !host.is_empty() {
            check_address(host)?;
        }
        match side_of(side)? {
            crate::journal::Side::Remote => {
                self.writer()
                    .enqueue(crate::queue::Op::Delete, host, PathBuf::new(), path)
                    .await
            }
            crate::journal::Side::Local => {
                let limit = owlery_settings::Settings::current().keep_replaced_bytes();
                let store = self.snapshots.clone();
                let target = PathBuf::from(path);
                // Off the runtime: copying up to the ceiling on a worker thread
                // blocks every other task on it, including the queue the user is
                // watching.
                let (kept, size) = tokio::task::spawn_blocking(move || {
                    use crate::snapshot::Kept;
                    use crate::transfer_check::{remove_local, LocalVersion};
                    let before = match LocalVersion::read(&target) {
                        Ok(Some(v)) => v,
                        Ok(None) => {
                            return (Kept::Nothing, Err(std::io::ErrorKind::NotFound.into()))
                        }
                        Err(e) => return (Kept::Nothing, Err(e)),
                    };
                    let kept = store.keep_within(&target, limit);
                    if let Some(reason) = kept.refusal("deleting it") {
                        return (kept, Err(std::io::Error::other(reason)));
                    }
                    let removed =
                        remove_local(&target, Some(before)).map_err(std::io::Error::other);
                    (kept, removed.map(|()| before.length()))
                })
                .await
                .map_err(|e| fdo::Error::Failed(format!("the delete did not run: {e}")))?;

                if let crate::snapshot::Kept::TooBig(size) = kept {
                    tracing::info!(
                        path,
                        size,
                        "too large to keep — this delete cannot be undone"
                    );
                }
                let entry = crate::journal::NewEntry::delete(
                    crate::journal::Side::Local,
                    host.to_owned(),
                    path.to_owned(),
                );
                match size {
                    Ok(size) => {
                        self.journal
                            .lock()
                            .await
                            .record(entry.bytes(size).keeping(kept.id()));
                        tracing::info!(path, "deleted");
                        Ok(0)
                    }
                    Err(e) => {
                        let reason = format!("could not delete {path}: {e}");
                        // The file is still there, so the copy is holding disk
                        // for a version nobody lost.
                        if let Some(snap) = kept.id() {
                            self.snapshots.forget(&snap);
                        }
                        self.journal
                            .lock()
                            .await
                            .record(entry.failed(reason.clone()));
                        Err(fdo::Error::Failed(reason))
                    }
                }
            }
        }
    }

    /// Remove one empty directory.
    ///
    /// Empty, always. `remove_dir_all` is not offered and never will be: a
    /// caller that means "and everything in it" has to say so file by file,
    /// which is what makes the copies get kept and the progress get shown.
    async fn remove_dir(&self, side: &str, host: &str, path: &str) -> fdo::Result<u64> {
        if !host.is_empty() {
            check_address(host)?;
        }
        match side_of(side)? {
            crate::journal::Side::Remote => {
                self.writer()
                    .enqueue(
                        crate::queue::Op::RemoveDir {
                            side: crate::journal::Side::Remote,
                        },
                        host,
                        PathBuf::new(),
                        path,
                    )
                    .await
            }
            crate::journal::Side::Local => {
                let entry = crate::journal::NewEntry::remove_folder(
                    crate::journal::Side::Local,
                    host.to_owned(),
                    path.to_owned(),
                );
                match std::fs::remove_dir(path) {
                    Ok(()) => {
                        self.journal.lock().await.record(entry);
                        Ok(0)
                    }
                    Err(e) => {
                        let reason = format!("could not remove {path}: {e}");
                        self.journal
                            .lock()
                            .await
                            .record(entry.failed(reason.clone()));
                        Err(fdo::Error::Failed(reason))
                    }
                }
            }
        }
    }

    /// Rename `from` to `to`, refusing if `to` is taken.
    ///
    /// The refusal is the point: a rename that replaced what was already called
    /// that would be the one thing the conflict dialog exists to prevent,
    /// arriving by a route that never asks.
    async fn rename(&self, side: &str, host: &str, from: &str, to: &str) -> fdo::Result<u64> {
        if !host.is_empty() {
            check_address(host)?;
        }
        match side_of(side)? {
            crate::journal::Side::Remote => {
                self.writer()
                    .enqueue(
                        crate::queue::Op::Rename { to: to.to_owned() },
                        host,
                        PathBuf::new(),
                        from,
                    )
                    .await
            }
            crate::journal::Side::Local => {
                let entry = crate::journal::NewEntry::rename(
                    crate::journal::Side::Local,
                    host.to_owned(),
                    from.to_owned(),
                    to.to_owned(),
                );
                match rename_no_replace(Path::new(from), Path::new(to)) {
                    Ok(()) => {
                        self.journal.lock().await.record(entry);
                        Ok(0)
                    }
                    Err(e) => {
                        let reason = if e.kind() == std::io::ErrorKind::AlreadyExists {
                            format!("{to} already exists")
                        } else {
                            format!("could not rename {from}: {e}")
                        };
                        self.journal
                            .lock()
                            .await
                            .record(entry.failed(reason.clone()));
                        Err(fdo::Error::Failed(reason))
                    }
                }
            }
        }
    }

    /// Create one directory, and the parents it needs.
    async fn make_dir(&self, side: &str, host: &str, path: &str) -> fdo::Result<u64> {
        if !host.is_empty() {
            check_address(host)?;
        }
        match side_of(side)? {
            crate::journal::Side::Remote => {
                self.writer()
                    .enqueue(crate::queue::Op::MakeDir, host, PathBuf::new(), path)
                    .await
            }
            crate::journal::Side::Local => {
                let entry = crate::journal::NewEntry::new_folder(
                    crate::journal::Side::Local,
                    host.to_owned(),
                    path.to_owned(),
                );
                match std::fs::create_dir_all(path) {
                    Ok(()) => {
                        self.journal.lock().await.record(entry);
                        Ok(0)
                    }
                    Err(e) => {
                        let reason = format!("could not create {path}: {e}");
                        self.journal
                            .lock()
                            .await
                            .record(entry.failed(reason.clone()));
                        Err(fdo::Error::Failed(reason))
                    }
                }
            }
        }
    }
}

/// Separate interface, same object: the queue is about work and this is about
/// secrets, and a client that only wants one should not have to know about the
/// other. `owlery-askpass` speaks only to this.
pub struct SecretService {
    secrets: crate::secrets::Secrets,
    queue: Option<Arc<Mutex<Queue>>>,
}

impl SecretService {
    #[must_use]
    pub fn new(secrets: crate::secrets::Secrets) -> Self {
        Self {
            secrets,
            queue: None,
        }
    }

    pub fn with_queue(mut self, queue: Arc<Mutex<Queue>>) -> Self {
        self.queue = Some(queue);
        self
    }

    /// Turn what the store decided into signals and a reply.
    ///
    /// An answer can raise further questions — the vault's master password
    /// after a host's password, a host's own password after a refused unlock —
    /// and they go out as ordinary `SecretNeeded` signals, so the window has
    /// one thing to listen for.
    async fn follow_up(
        &self,
        id: u64,
        outcome: crate::secrets::Outcome,
        emitter: &SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        use crate::secrets::Outcome;
        let (questions, reply) = match outcome {
            Outcome::Unknown => {
                tracing::info!(id, "the credential request has already closed");
                return Err(fdo::Error::InvalidArgs(
                    "This credential request has expired. Retry the connection or transfer.".into(),
                ));
            }
            Outcome::Done => return Ok(()),
            Outcome::Then(questions) => (questions, Ok(())),
            Outcome::StorageFailed { reason, questions } => {
                (questions, Err(fdo::Error::Failed(reason.to_owned())))
            }
        };
        for q in questions {
            tracing::info!(id = q.id, tag = %q.tag, "asking a follow-up question");
            Self::secret_needed(emitter, q.id, &q.tag, &q.prompt).await?;
        }
        reply
    }
}

#[interface(name = "io.owlery.Secrets1")]
impl SecretService {
    /// Called by `owlery-askpass` when `ssh` needs a password or passphrase.
    ///
    /// Blocks until somebody answers or the request times out, because that is
    /// the shape of `ssh`'s askpass contract: the helper prints one line and
    /// exits, and there is no way to say "later".
    ///
    /// `&self`, deliberately: a `&mut self` method is exclusive, so a second
    /// host asking while the first is waiting for a human would queue behind it
    /// — three minutes of the daemon answering nothing.
    async fn ask(
        &self,
        tag: &str,
        prompt: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        use crate::secrets::Ask;
        // It answers with a stored password, so not to just anyone.
        crate::caller::check(conn, &header, crate::caller::Allowed::WindowOrAskpass).await?;
        match self.secrets.ask(tag, prompt).await {
            Ask::Cached(secret) => Ok(secret),
            // Somebody is already being asked about this host — or the vault
            // that holds it is already being unlocked. Wait for that answer
            // without emitting a second signal — otherwise the window puts two
            // dialogs for one password on screen, and answering one leaves the
            // other sitting there.
            Ask::Joined { id, waiter } => {
                tracing::info!(id, tag, "waiting on a prompt already on screen");
                self.secrets.wait(id, waiter).await.ok_or_else(|| {
                    fdo::Error::Failed("nobody answered the credential prompt".to_owned())
                })
            }
            Ask::Ask { id, waiter } => {
                // Emitted only after the pending entry exists, or an answer
                // could arrive before there is anything to answer.
                Self::secret_needed(&emitter, id, tag, prompt).await?;
                tracing::info!(id, tag, "asking for a secret");
                match self.secrets.wait(id, waiter).await {
                    Some(secret) => Ok(secret),
                    // An error rather than an empty string: an empty password is
                    // a password, and ssh would try it.
                    None => Err(fdo::Error::Failed(
                        "nobody answered the credential prompt".to_owned(),
                    )),
                }
            }
            // The vault holds this host's password. What goes on screen is the
            // master-password prompt; what comes back down `waiter` is the
            // host's password — out of the vault, or from the human if the
            // vault is never opened. The asker cannot tell the difference,
            // which is the point: `owlery-askpass` knows nothing about vaults.
            Ask::Unlock { question, waiter } => {
                Self::secret_needed(&emitter, question.id, &question.tag, &question.prompt).await?;
                tracing::info!(
                    id = question.id,
                    tag,
                    "asking for the vault's master password"
                );
                match self.secrets.wait(question.id, waiter).await {
                    Some(secret) => Ok(secret),
                    None => Err(fdo::Error::Failed(
                        "nobody answered the credential prompt".to_owned(),
                    )),
                }
            }
        }
    }

    /// Ask on behalf of one queue job, so cancellation retires only its waiter.
    async fn ask_for_job(
        &self,
        tag: &str,
        prompt: &str,
        job_id: u64,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<String> {
        crate::caller::check(conn, &header, crate::caller::Allowed::WindowOrAskpass).await?;
        let queue = self
            .queue
            .as_ref()
            .ok_or_else(|| fdo::Error::Failed("No queue is available".into()))?;
        if !queue
            .lock()
            .await
            .get(job_id)
            .is_some_and(|job| job.state == JobState::Running && job.host == tag)
        {
            return Err(fdo::Error::Failed(
                "The operation was paused or cancelled".into(),
            ));
        }
        let wait_for_stop = async {
            loop {
                if !queue
                    .lock()
                    .await
                    .get(job_id)
                    .is_some_and(|job| job.state == JobState::Running && job.host == tag)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        };
        let answer = tokio::select! {
            answer = self.ask(tag, prompt, emitter, conn, header) => answer,
            () = wait_for_stop => Err(fdo::Error::Failed("The operation was paused or cancelled".into())),
        };
        self.secrets.pending_ids().await;
        answer
    }

    async fn pending(&self) -> Vec<u64> {
        self.secrets.pending_ids().await
    }

    /// Subscribe before calling this, so a question cannot fall between
    /// opening the window and the first signal. Only the window needs the text.
    async fn pending_questions(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<(u64, String, String)>> {
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        Ok(self
            .secrets
            .pending_questions()
            .await
            .into_iter()
            .map(|q| (q.id, q.tag, q.prompt))
            .collect())
    }

    /// Emitted when a human needs to be asked something. The window listens.
    #[zbus(signal)]
    pub async fn secret_needed(
        emitter: &SignalEmitter<'_>,
        id: u64,
        tag: &str,
        prompt: &str,
    ) -> zbus::Result<()>;

    /// Answer a prompt.
    ///
    /// The answer is always held for the daemon's lifetime, so a queue of fifty
    /// files asks once. It reaches the OS keyring only when `remember` is set,
    /// which the prompt leaves off by default: storing a password is the user's
    /// decision every time, not a consequence of answering.
    async fn provide_secret(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
        id: u64,
        secret: &str,
        remember: bool,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        // The window's, and only the window's: an answer here can key the
        // vault to a password of the caller's choosing, and removing it takes
        // every stored password with it (2026-12-09).
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        self.follow_up(
            id,
            self.secrets.provide(id, secret.to_owned(), remember).await,
            &emitter,
        )
        .await
    }

    /// Refuse a prompt: `ssh` gets nothing and fails, which is the right outcome
    /// for "I do not want to type this".
    async fn cancel_secret(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
        id: u64,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        self.follow_up(id, self.secrets.cancel(id).await, &emitter)
            .await
    }

    /// A window uses this counter to distinguish a failed sign-in from a
    /// connection which never reached authentication.
    async fn credential_uses(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
        tag: &str,
    ) -> fdo::Result<u64> {
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        Ok(self.secrets.served(tag).await)
    }

    /// Ask afresh after a failed sign-in without removing anything on disk.
    async fn retry_secret(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
        tag: &str,
        before: u64,
    ) -> fdo::Result<bool> {
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        Ok(self.secrets.retry_after(tag, before).await)
    }

    /// Forget a host's secret, including the saved copy.
    async fn forget_secret(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
        tag: &str,
    ) -> fdo::Result<bool> {
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        Ok(self.secrets.forget(tag).await)
    }

    /// How many hosts a secret is held for. Never the secrets — this exists so a
    /// UI can say "3 remembered this session" and a test can check the cache.
    ///
    /// A method rather than a property: zbus caches properties on the client and
    /// invalidates them on `PropertiesChanged`, which this would have to emit on
    /// every answer and every forget. A count that goes stale the moment it
    /// matters is worse than one the caller has to ask for.
    async fn remembered(&self) -> u32 {
        self.secrets.known_hosts().await as u32
    }

    /// Whether there is a vault, how many passwords it holds, and whether it
    /// is open. A method, not a property: it changes without a signal.
    async fn vault_status(&self) -> (bool, u32, bool) {
        let (exists, entries, unlocked) = self.secrets.vault_status().await;
        (exists, entries as u32, unlocked)
    }

    /// Change the vault's master password. The questions arrive as
    /// `SecretNeeded` like any other — unlock first if it is locked, then the
    /// new password — so the window's listener learns nothing new.
    async fn change_master_password(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        // The window's, and only the window's: an answer here can key the
        // vault to a password of the caller's choosing, and removing it takes
        // every stored password with it (2026-12-09).
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        match self.secrets.change_master().await {
            Ok(outcome) => self.follow_up(0, outcome, &emitter).await,
            Err(why) => Err(fdo::Error::Failed(why.to_owned())),
        }
    }

    /// Remove the vault and every password in it; answers how many went.
    async fn remove_vault(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<u32> {
        // The window's, and only the window's: an answer here can key the
        // vault to a password of the caller's choosing, and removing it takes
        // every stored password with it (2026-12-09).
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        self.secrets
            .remove_vault()
            .await
            .map(|n| n as u32)
            .map_err(fdo::Error::Failed)
    }
}

/// One open edit session, as it crosses the bus.
///
/// Flattened to primitives for the same reason [`JobView`] is: the wire format
/// is a promise to every client and the internal [`crate::edit::Session`] must
/// stay free to change.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Type)]
pub struct EditView {
    pub id: u64,
    pub host: String,
    /// The file on the server.
    pub remote: String,
    /// The working copy the editor has open.
    pub working: String,
    /// Earlier editor paths, preserved and no longer sent to the server.
    pub kept: Vec<String>,
    /// `fetching`, `ready`, `saving`, `stale` or `failed`. A string rather than
    /// a number for the same reason `direction` and `side` are strings on this
    /// bus: `busctl introspect` should be readable by a person debugging it.
    pub state: String,
    /// What to say about `stale` or `failed`. Empty otherwise.
    pub note: String,
    /// How many times this file has gone back to the server.
    pub saves: u32,
    /// Whether the working copy holds something the server has not got. False
    /// while the first fetch is still going, where the honest answer is "we
    /// cannot say yet" — but a client's only use for it is deciding whether
    /// closing costs anything, and during a fetch it does not.
    pub unsent: bool,
}

impl From<&crate::edit::Session> for EditView {
    fn from(s: &crate::edit::Session) -> EditView {
        use crate::edit::Phase;
        EditView {
            id: s.id,
            host: s.host.clone(),
            remote: s.remote.clone(),
            working: s.working.to_string_lossy().into_owned(),
            kept: s
                .kept
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            state: match s.phase {
                Phase::Fetching => "fetching",
                Phase::Ready => "ready",
                Phase::Saving => "saving",
                Phase::Stale => "stale",
                Phase::Failed => "failed",
            }
            .to_owned(),
            note: s.note.clone(),
            saves: s.saves,
            unsent: s.unsent().unwrap_or(false),
        }
    }
}

/// `io.owlery.Edit1` — opening a remote file in an editor and sending it back.
///
/// Thin on purpose. Everything this interface can be asked is "start", "stop"
/// and "what is going on"; the loop itself is a task (`edit::run`) and the
/// decisions are in `edit.rs`. The window's part is launching the editor, which
/// is the one piece of this that genuinely belongs to a process with a display.
pub struct EditService {
    edits: Arc<Mutex<crate::edit::Edits>>,
    root: PathBuf,
    writer: QueueWriter,
    announce: Arc<tokio::sync::Notify>,
}

impl EditService {
    #[must_use]
    pub fn new(
        edits: Arc<Mutex<crate::edit::Edits>>,
        root: PathBuf,
        queue: Arc<Mutex<Queue>>,
        path: PathBuf,
        wake: Arc<tokio::sync::Notify>,
        queue_announce: Arc<tokio::sync::Notify>,
        announce: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            edits,
            root,
            writer: QueueWriter {
                queue,
                path,
                wake,
                announce: queue_announce,
            },
            announce,
        }
    }
}

#[interface(name = "io.owlery.Edit1")]
impl EditService {
    /// Start editing `remote` on `host`. Answers the session id and the path to
    /// open in an editor.
    ///
    /// The path comes back **before the file is there**, and that is not an
    /// oversight: the caller needs somewhere to point once the fetch lands, and
    /// a call that waited for the transfer would be a D-Bus method blocking on a
    /// network round trip. Watch `EditsChanged` for the session reaching
    /// `ready`, and open it then — an editor pointed at a file mid-download
    /// fires its own "the file changed on disk" prompt within the second.
    ///
    /// Asking for a file that is already open answers with the session it
    /// already has, because that is what pressing the same key twice means.
    async fn begin(&self, host: &str, remote: &str) -> fdo::Result<(u64, String)> {
        check_address(host)?;
        let (id, working, fresh) = {
            let mut edits = self.edits.lock().await;
            edits
                .begin(&self.root, host, remote)
                .map_err(|e| fdo::Error::IOError(format!("could not make room to edit: {e}")))?
        };
        if fresh {
            let job = self
                .writer
                .enqueue(
                    crate::queue::Op::Transfer {
                        direction: Direction::Download,
                        and_remove_source: false,
                        // A fetch replaces the working copy, which is ours and
                        // is empty. Nothing to protect.
                        only_if_unchanged: None,
                    },
                    host,
                    working.clone(),
                    remote,
                )
                .await?;
            self.edits.lock().await.fetching(id, job);
            tracing::info!(id, job, host, remote, "editing");
        }
        self.announce.notify_one();
        Ok((id, working.to_string_lossy().into_owned()))
    }

    /// Open the server version in a fresh working copy. The previous editor
    /// path is kept permanently and no longer watched. Wait for `ready` before
    /// launching the editor, just as for `Begin`.
    async fn reload(&self, id: u64) -> fdo::Result<(u64, String)> {
        // Same lock order as the poll: edits, then queue. No second caller can
        // begin or stop the replacement between allocation and enqueueing.
        let mut edits = self.edits.lock().await;
        let (next, working) = edits
            .reload(&self.root, id)
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        let session = edits.get(next).expect("just created");
        let job = self
            .writer
            .enqueue(
                crate::queue::Op::Transfer {
                    direction: Direction::Download,
                    and_remove_source: false,
                    only_if_unchanged: None,
                },
                &session.host,
                working.clone(),
                &session.remote,
            )
            .await;
        match job {
            Ok(job) => edits.fetching(next, job),
            Err(reason) => {
                edits.fetch_failed(next, reason.to_string());
                self.announce.notify_one();
                return Err(reason);
            }
        }
        self.announce.notify_one();
        Ok((next, working.to_string_lossy().into_owned()))
    }

    /// Stop editing. Answers where the working copy was left, or an empty string
    /// when it was removed.
    ///
    /// Removed only when the server demonstrably has the same bytes — see
    /// [`crate::edit::Edits::end`]. The path comes back rather than being logged
    /// because the caller is the one with a user to tell.
    async fn end(&self, id: u64) -> fdo::Result<String> {
        let ended = self.edits.lock().await.end(id);
        self.announce.notify_one();
        match ended {
            Some(crate::edit::Ended::Removed) => Ok(String::new()),
            Some(crate::edit::Ended::Kept { working }) => {
                Ok(working.to_string_lossy().into_owned())
            }
            None => Err(fdo::Error::Failed(format!("no edit session {id}"))),
        }
    }

    /// Every open session, oldest first.
    async fn list(&self) -> Vec<EditView> {
        self.edits
            .lock()
            .await
            .sessions()
            .iter()
            .map(EditView::from)
            .collect()
    }

    /// Something about the sessions changed: re-read with `List`.
    ///
    /// Coarse, like `QueueChanged`, and for the same reason — the list is short,
    /// re-reading cannot drift, and a client applying deltas eventually does.
    #[zbus(signal)]
    pub async fn edits_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Where the queue lives: `$XDG_STATE_HOME/owlery/queue.json`.
///
/// State, not config and not cache — it is machine-written and must not be wiped by
/// a cache clear, but it is also not something a user hand-edits.
pub fn queue_path() -> anyhow::Result<PathBuf> {
    Ok(state_dir()?.join("queue.json"))
}

/// `$XDG_STATE_HOME/owlery`, where everything machine-written and durable lives.
pub fn state_dir() -> anyhow::Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("io", "owlery", "owlery")
        .ok_or_else(|| anyhow::anyhow!("could not determine a state directory"))?;
    Ok(dir_of(&dirs).to_path_buf())
}

fn dir_of(dirs: &directories::ProjectDirs) -> &Path {
    // `directories` only exposes state_dir on platforms that define one; Linux does.
    dirs.state_dir().unwrap_or_else(|| dirs.data_dir())
}

/// Rename, refusing if anything at all is at `to` — a dangling symlink
/// included, which `Path::exists` calls free because it follows the link.
///
/// One system call (`RENAME_NOREPLACE`) rather than a check and then a
/// rename: a file created in between used to be replaced, with nothing kept
/// (2026-12-09). Filesystems that do not support the flag get the check and
/// the rename, with the check at least made on the link itself.
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(e) if e == rustix::io::Errno::EXIST => {
            Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
        }
        Err(e) if e == rustix::io::Errno::INVAL || e == rustix::io::Errno::NOSYS => {
            if to.symlink_metadata().is_ok() {
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
            }
            std::fs::rename(from, to)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn file_versions_are_path_scoped_and_compare_current_bytes() {
        use crate::journal::{Journal, NewEntry, Side};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("note");
        std::fs::write(&path, b"before\n").unwrap();
        let store = crate::snapshot::Store::new(root.path().join("snapshots"));
        let kept = store.keep(&path).id().unwrap();
        let mut journal = Journal::open(root.path().join("journal.json"));
        let id = journal.record(
            NewEntry::transfer(
                Side::Local,
                "server".into(),
                path.to_string_lossy().into(),
                "/note".into(),
            )
            .keeping(Some(kept.clone())),
        );
        journal.record(NewEntry::transfer(
            Side::Remote,
            "server".into(),
            path.to_string_lossy().into(),
            "/note".into(),
        ));
        let service = HistoryService::new(
            Arc::new(Mutex::new(journal)),
            store.clone(),
            Arc::new(Mutex::new(Queue::new())),
            root.path().join("queue.json"),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let versions: Vec<crate::history_detail::Version> =
            serde_json::from_str(&service.versions_for_operation(id).await.unwrap()).unwrap();
        assert_eq!(versions.len(), 1);
        assert!(versions[0].available);
        std::fs::write(&path, b"after\n").unwrap();
        let diff: crate::history_detail::Difference =
            serde_json::from_str(&service.diff_version(id).await.unwrap()).unwrap();
        assert!(diff.text.contains("-before\n+after\n"));
        store.forget(&kept);
        assert!(service.diff_version(id).await.is_err());
        let versions: Vec<crate::history_detail::Version> =
            serde_json::from_str(&service.versions_for_operation(id).await.unwrap()).unwrap();
        assert!(!versions[0].available);
    }
    #[tokio::test]
    async fn live_history_diff_reads_remote_without_a_queue_job() {
        use crate::journal::{Journal, NewEntry, Side};
        let Some(rig) = owlery_testkit::rig::find() else {
            return;
        };
        let uploads = rig.sandbox.parent().unwrap().join("uploads");
        std::fs::create_dir_all(&uploads).unwrap();
        let remote = tempfile::Builder::new()
            .prefix("history-diff-test-")
            .tempdir_in(uploads)
            .unwrap();
        let path = remote.path().join("note");
        std::fs::write(&path, b"before\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        let store = crate::snapshot::Store::new(root.path().join("snapshots"));
        let kept = store.keep(&path).id().unwrap();
        let mut journal = Journal::open(root.path().join("journal.json"));
        let id = journal.record(
            NewEntry::transfer(
                Side::Remote,
                "spike-direct".into(),
                path.to_string_lossy().into(),
                "/staged".into(),
            )
            .keeping(Some(kept)),
        );
        std::fs::write(&path, b"current\n").unwrap();
        let queue = Arc::new(Mutex::new(Queue::new()));
        let service = HistoryService::new(
            Arc::new(Mutex::new(journal)),
            store,
            queue.clone(),
            root.path().join("queue.json"),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        )
        .with_access(crate::remote_access::Access {
            ssh_config: Some(rig.dir.join("ssh_config")),
            secrets: crate::secrets::Secrets::in_memory_only(),
            emitter: None,
        });
        let diff: crate::history_detail::Difference =
            serde_json::from_str(&service.diff_version(id).await.unwrap()).unwrap();
        assert!(diff.text.contains("-before\n+current\n"));
        assert!(queue.lock().await.is_empty());
        assert_eq!(std::fs::read(path).unwrap(), b"current\n");
    }
    use super::*;
    use crate::queue::Direction;

    #[tokio::test]
    async fn a_failed_connection_address_must_not_be_written_to_the_queue() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("queue.json");
        let queue = Arc::new(Mutex::new(Queue::new()));
        let mut service =
            QueueService::new(queue.clone(), path.clone(), Arc::default(), Arc::default());
        let host = "ftps://u:example-pass@host";
        assert!(service.enqueue("upload", host, "/a", "/a").await.is_err());
        assert!(service
            .enqueue_move("download", host, "/a", "/a")
            .await
            .is_err());
        assert!(queue.lock().await.is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn a_failed_job_carries_its_reason_across_the_bus() {
        let mut q = Queue::new();
        let id = q.enqueue(
            Direction::Upload,
            "prod".into(),
            PathBuf::from("/tmp/a"),
            "/srv/a".into(),
        );
        q.bump_attempts(id);
        q.bump_attempts(id);
        q.set_state(
            id,
            JobState::Failed {
                reason: "connection reset".into(),
            },
        );
        let view = JobView::from(q.get(id).unwrap());
        assert_eq!(view.state, "failed");
        assert_eq!(view.detail, "connection reset (attempt 2)");
        q.give_up(id, "The destination changed.".into());
        let refused = JobView::from(q.get(id).unwrap());
        assert!(!refused.will_retry);
        assert_eq!(refused.detail, "The destination changed.");
    }

    #[test]
    fn unknown_total_crosses_the_bus_as_zero() {
        let mut q = Queue::new();
        let id = q.enqueue(
            Direction::Download,
            "prod".into(),
            PathBuf::from("/tmp/b"),
            "/srv/b".into(),
        );
        assert_eq!(JobView::from(q.get(id).unwrap()).bytes_total, 0);
    }

    #[test]
    fn the_wire_says_whether_a_failure_is_coming_back() {
        let mut q = Queue::new();
        let id = q.enqueue(
            Direction::Download,
            "prod".into(),
            PathBuf::from("/tmp/b"),
            "/srv/b".into(),
        );
        q.bump_attempts(id);
        q.set_state(
            id,
            crate::queue::JobState::Failed {
                reason: "connection reset".into(),
            },
        );
        let view = JobView::from(q.get(id).unwrap());
        assert_eq!(view.state, "failed");
        assert!(
            view.will_retry,
            "a client that could not tell this from a final failure would report              a loss the daemon is about to undo"
        );

        for _ in 1..crate::queue::MAX_ATTEMPTS {
            q.bump_attempts(id);
        }
        assert!(!JobView::from(q.get(id).unwrap()).will_retry);
    }

    #[test]
    fn an_unmeasured_speed_crosses_the_bus_as_zero_and_a_measured_one_survives() {
        let mut q = Queue::new();
        let id = q.enqueue(
            Direction::Download,
            "prod".into(),
            PathBuf::from("/tmp/b"),
            "/srv/b".into(),
        );
        // Queued, so nothing is moving and there is nothing to say.
        assert_eq!(JobView::from(q.get(id).unwrap()).bytes_per_second, 0);

        q.set_state(id, crate::queue::JobState::Running);
        q.set_rate(id, Some(8_100_000));
        assert_eq!(
            JobView::from(q.get(id).unwrap()).bytes_per_second,
            8_100_000
        );
    }

    #[test]
    fn direction_round_trips_to_the_words_the_ui_uses() {
        let mut q = Queue::new();
        let up = q.enqueue(Direction::Upload, "h".into(), "/l".into(), "/r".into());
        let down = q.enqueue(Direction::Download, "h".into(), "/l".into(), "/r".into());
        assert_eq!(JobView::from(q.get(up).unwrap()).direction, "upload");
        assert_eq!(JobView::from(q.get(down).unwrap()).direction, "download");
    }

    #[test]
    fn a_local_rename_never_replaces_what_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("a.txt");
        let to = dir.path().join("b.txt");
        std::fs::write(&from, b"a").unwrap();
        std::fs::write(&to, b"b").unwrap();
        let e = super::rename_no_replace(&from, &to).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&to).unwrap(), b"b");

        // A dangling link is something there, though `exists()` says not.
        std::fs::remove_file(&to).unwrap();
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &to).unwrap();
        assert!(!to.exists());
        let e = super::rename_no_replace(&from, &to).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(to.symlink_metadata().unwrap().file_type().is_symlink());

        let free = dir.path().join("c.txt");
        super::rename_no_replace(&from, &free).unwrap();
        assert_eq!(std::fs::read(&free).unwrap(), b"a");
    }
}
