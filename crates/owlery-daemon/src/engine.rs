// SPDX-License-Identifier: GPL-3.0-or-later

//! The worker that actually moves files.
//!
//! Takes jobs off the queue, runs them through [`owlery_transport`], and writes
//! progress and outcomes back. Everything durable it needs already exists: the
//! queue survives restarts, and the transport stages through `.filepart` so a
//! half-finished job is a resume point rather than a mess.
//!
//! One transfer at a time by default, and up to [`MAX_TRANSFERS_AT_ONCE`] when
//! the user asks (`Settings::transfers_at_once`). It was one, deliberately,
//! until a single transfer was known to be correct; the parallel version keeps
//! that one correct by changing as little as possible around it. The three
//! things concurrency multiplies, and where each is answered:
//!
//! * **Two workers taking one job.** [`Queue::claim_next`] finds and marks the
//!   job under one lock, so a job is `Running` before anyone else can see it.
//! * **Ordering the serial loop gave for free.** A move's `RemoveDir` runs
//!   after the transfers out of that folder because [`Queue::next_runnable`]
//!   holds every non-transfer while anything ahead of it is queued or running
//!   — and, like the serial loop, walks past a paused job or one waiting out
//!   a backoff.
//! * **A speed cap applied per transfer instead of per host.** Transfers to
//!   one host charge one [`crate::limit::Shared`] bucket between them.
//!
//! The workers are all spawned at startup and *gated* rather than resized: a
//! worker whose index is at or above the configured count simply does not
//! claim. That makes a setting change take effect at the next claim with no
//! pool to grow or shrink, and a job in flight finishes even if the number is
//! lowered under it — stopping a half-done transfer to obey a preference would
//! be the preference costing the user work.

use owlery_settings::MAX_TRANSFERS_AT_ONCE;

use crate::queue::{Direction, InitialDestination, JobState, MoveSource, Queue};
use crate::transfer_check::{prepare_download, LocalVersion};
use owlery_transport::{
    describe, Progress, RemoteVersion, SystemSsh, Target, Transport, TransportError,
};
use std::num::NonZeroU64;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};

/// How often progress reaches the window.
///
/// Not every chunk: at a 64 KiB chunk that would be hundreds of announcements a
/// second for no benefit.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// How many progress ticks pass between writes of the queue file: every five
/// seconds. It is safe to be behind here because `bytes_done` is a display
/// value — the `.filepart` on disk is the ledger a resume actually reads, so a
/// stale count costs an inaccurate progress bar after a crash, never a lost or
/// repeated byte. State changes are still written the moment they happen.
const SAVE_PROGRESS_EVERY: u32 = 20;

const HISTORY_FAILED: &str = "The operation finished, but Owlery could not save it to History. The queue still holds the previous version. Keep this row, check free space and permissions, then restart the daemon to recover it.";

/// The most this will read back to check whether a file being edited in place
/// changed on the server.
///
/// Its own number rather than the user's "keep replaced files" ceiling, because
/// they answer different questions — see [`Engine::still_theirs`]. Generous
/// against anything a person opens in a text editor and small against anything
/// that would be a surprising amount of network: a file bigger than this is not
/// what editing in place is for, and the refusal says so.
const MAX_EDIT_CHECK_BYTES: u64 = 64 * 1024 * 1024;

/// Wait before retrying attempt `n`: 2s, 4s, 8s, 16s, capped.
///
/// Backing off matters more than it looks. The common failure is a server that
/// went away, and five immediate retries turn one outage into five failed
/// connections and a queue that gives up in under a second.
fn backoff(attempts: u32) -> Duration {
    Duration::from_secs(2u64.saturating_pow(attempts.min(4)))
}

/// Everything the engine needs, named.
///
/// A struct rather than eight positional arguments: at the call site
/// `Arc::clone(&queue), path, ssh_config, wake, announce, ...` is a line nobody
/// can read, and the two `Arc<Notify>` in the middle mean different things and
/// look identical.
#[derive(Clone)]
pub struct Deps {
    pub queue: Arc<Mutex<Queue>>,
    /// Where the queue is persisted.
    pub path: PathBuf,
    /// Passed to `ssh -F`. `None` means the user's own `~/.ssh/config`.
    pub ssh_config: Option<PathBuf>,
    /// Poked when work arrives, so the engine starts without waiting for a poll.
    pub wake: Arc<Notify>,
    /// Poked after every checkpoint, so the bus emits `QueueChanged`.
    pub announce: Arc<Notify>,
    pub secrets: crate::secrets::Secrets,
    pub journal: Arc<Mutex<crate::journal::Journal>>,
    pub snapshots: crate::snapshot::Store,
    /// How a question reaches the screen from here. `ssh` has `SSH_ASKPASS`
    /// and asks the daemon itself; FTP has no such hook, so for an FTP job the
    /// engine is the one asking, and a question nobody can see is a job that
    /// hangs. `None` in tests that never open an FTP session.
    pub emitter: Option<zbus::object_server::SignalEmitter<'static>>,
}

/// The hook the transport calls after every chunk: report where the transfer
/// has got to, hold it to the speed limit, and stop when the job is stopped.
///
/// This is the only place the engine gets inside the transport's chunk loop, and
/// it is called *after* a chunk has been written and *before* the next one is
/// asked for. That is the same choice `owlery_testkit::chaos::throttle`
/// documents and for the same reason: waiting after delivering a chunk and
/// before asking for the next one is a transfer that goes slowly, where waiting
/// once everything has arrived is a transfer that went at wire speed and then
/// idled — invisible to exactly the link it was meant to spare. For an upload
/// that is exact, since nothing more is written until the wait is over; for a
/// download it is the point where we stop reading, and TCP's own flow control
/// is what carries the pause back to the server once the buffers fill.
///
/// The cap is read from a shared cell on every chunk rather than captured once,
/// because the reporter refreshes it four times a second from the settings file.
/// Nobody has set a limit in the common case, and that case is a relaxed load
/// and a compare.
fn paced_progress(
    bytes: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    cap: Arc<AtomicU64>,
    limiter: crate::limit::Lease,
    scheduled_pause: Arc<AtomicBool>,
) -> impl FnMut(u64) -> ControlFlow<()> + Send {
    // What the previous call reported, so the limiter is charged for what
    // *moved* rather than for the running total. `None` until the first call:
    // a resumed download opens holding whatever the `.filepart` already had, and
    // charging a fresh limiter for bytes that were on disk before this run began
    // would start it with a wait measured in minutes. It costs one unpaced
    // chunk at the head of every transfer, which is the granularity the whole
    // feature works at anyway.
    let mut seen: Option<u64> = None;
    move |done: u64| {
        bytes.store(done, Ordering::Relaxed);
        // Asked before pacing as well as inside it: a job cancelled while the
        // last wait was running must not begin another one.
        if stop.load(Ordering::Relaxed) {
            return ControlFlow::Break(());
        }
        if crate::limit::wait_for_window(&scheduled_pause, &stop).is_break() {
            return ControlFlow::Break(());
        }
        let moved = seen.map_or(0, |s| done.saturating_sub(s));
        seen = Some(done);
        let current_cap = cap.load(Ordering::Relaxed);
        let wait = limiter.charge(Instant::now(), moved, NonZeroU64::new(current_cap));
        crate::limit::pace_dynamic(
            wait,
            current_cap,
            &cap,
            &scheduled_pause,
            &stop,
            |new_cap| limiter.charge(Instant::now(), 0, NonZeroU64::new(new_cap)),
        )
    }
}

/// Allow a slow readback or object-store copy to take as long as needed.
/// Poll progress before the timer so returning from a bandwidth pause
/// resets the clock even if the previous deadline has already passed.
async fn while_active<T>(
    activity: &Notify,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            result = &mut work => return Some(result),
            () = activity.notified() => {},
            () = tokio::time::sleep(Duration::from_secs(30)) => return None,
        }
    }
}

fn reporting_activity<'a, 'p: 'a>(
    activity: &'a Notify,
    progress: &'a mut Progress<'p>,
) -> impl FnMut(u64) -> ControlFlow<()> + Send + 'a + use<'a, 'p> {
    move |n| {
        let result = progress(n);
        activity.notify_one();
        result
    }
}

/// Once the intent is durable we cannot safely honour Cancel or Retry.
/// A silent server must still let the user reach recovery. Discard the
/// session on failure: it could deliver the old reply to the next job.
async fn final_reply(
    path: &str,
    activity: &Notify,
    request: impl std::future::Future<Output = Result<(), TransportError>>,
) -> Result<(), TransportError> {
    while_active(activity, request).await.unwrap_or_else(|| {
        Err(TransportError::Transfer {
            path: path.to_owned(),
            source: Box::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "The server did not confirm the change. Check both folders before trying again.",
            )),
        })
    })
}

const REMOTE_STAGING_RANDOM_BYTES: usize = 24;

/// These exact namespaces are daemon-owned scratch, never sync input.
/// Keeping the lengths beside the builders prevents a new staging format
/// from quietly being copied by another background profile.
#[must_use]
pub fn is_transfer_staging(name: &str) -> bool {
    let reserved = |name: &str, prefix: &str, len: usize| {
        name.strip_prefix(prefix).is_some_and(|tail| {
            tail.len() == len && tail.bytes().all(|b| b.is_ascii_alphanumeric())
        })
    };
    reserved(
        name.strip_suffix(".filepart").unwrap_or(name),
        ".owlery-upload-",
        REMOTE_STAGING_RANDOM_BYTES,
    ) || reserved(
        name,
        crate::download_stage::PREFIX,
        crate::download_stage::RANDOM_BYTES,
    )
}

/// A legacy multipart record can have any filename. Only validated,
/// daemon-assigned private names can authorize removing visible files.
fn upload_stage_parent(stage: &str) -> Option<&str> {
    let (parent, name) = stage.rsplit_once('/')?;
    if !stage.starts_with('/')
        || stage.contains(['\r', '\n'])
        || !name.starts_with(".owlery-upload-")
        || name.ends_with(".filepart")
        || !is_transfer_staging(name)
        || !stage[1..].split('/').all(owlery_transport::is_entry_name)
    {
        return None;
    }
    Some(if parent.is_empty() { "/" } else { parent })
}

/// Reviewed paths were absolute and canonical when approved. A job can
/// start hours later or resume under a different directory tree.
async fn reviewed_parent(t: &mut dyn Transport, path: &str) -> bool {
    let Some(parent) = std::path::Path::new(path)
        .parent()
        .filter(|p| p.is_absolute())
        .and_then(|p| p.to_str())
    else {
        return false;
    };
    matches!(tokio::time::timeout(Duration::from_secs(10), t.realpath(parent)).await,
        Ok(Ok(actual)) if actual.trim_end_matches('/') == parent.trim_end_matches('/'))
}

/// A paused copy may have a perfectly plausible size and time but hold
/// bytes from two different versions. Compare the private file before
/// putting anything at the user's destination, outside the queue lock.
async fn compare_download(
    t: &mut dyn Transport,
    remote: &str,
    dir: &crate::download_stage::OpenStage,
    length: u64,
    relay: &mut Progress<'_>,
) -> Result<LocalVersion, String> {
    let (file, version) = dir.completed().map_err(|e| e.to_string())?;
    let activity = Notify::new();
    let matched = while_active(
        &activity,
        t.matches_file(
            remote,
            file,
            length,
            &mut reporting_activity(&activity, relay),
        ),
    )
    .await
    .ok_or("The server stopped answering. Check the connection and retry.")?
    .map_err(|e| owlery_transport::plain(&e))?;
    matched.map(|_| version).ok_or_else(|| {
        "The saved bytes no longer match the server file. Refresh and start a new download.".into()
    })
}

/// A plain Replace also has a precondition once a transfer has started.
/// Never replace an intervening edit while keeping an older version in
/// History. A missing destination still needs a no-clobber commit.
enum UploadTarget<'a> {
    Add { ftp: bool },
    Reviewed(&'a str),
    Saved(&'a str),
    Unretained,
}

impl<'a> UploadTarget<'a> {
    fn for_job(host: &str, guard: Option<&'a str>, before: &'a crate::snapshot::Kept) -> Self {
        use crate::snapshot::Kept;
        match guard {
            Some(expected) if crate::queue::expects_free_name(expected) => Self::Add {
                ftp: expected == crate::queue::FTP_INTERACTIVE_ADD,
            },
            Some(digest) => Self::Reviewed(digest),
            None => match before {
                Kept::Nothing => Self::Add {
                    ftp: matches!(owlery_transport::FtpAddress::parse(host), Ok(Some(_))),
                },
                Kept::Yes(id) => Self::Saved(id),
                Kept::TooBig(_) => Self::Unretained,
                Kept::Failed(_) => unreachable!("failed snapshots stop before upload"),
            },
        }
    }
}

enum GuardedUploadError {
    Transport(TransportError),
    Refused(String),
    Unconfirmed(String),
}

// The initial snapshot and reviewed-edit preflight can both return
// early. Dropping a JoinHandle alone detaches the progress task.
struct Reporter(tokio::task::JoinHandle<()>);

impl Drop for Reporter {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct Engine {
    queue: Arc<Mutex<Queue>>,
    path: PathBuf,
    /// Passed through to `ssh -F`. `None` means ssh reads the user's own
    /// `~/.ssh/config`, which is the normal case; tests point it at the rig.
    ssh_config: Option<PathBuf>,
    wake: Arc<Notify>,
    /// When each failed job may next be tried. In memory on purpose: a restart
    /// should retry immediately, because a restart is itself evidence that
    /// something changed.
    retry_at: std::sync::Mutex<std::collections::HashMap<u64, Instant>>,
    /// The credential store, so a rejected password can be dropped rather than
    /// retried until the attempt limit.
    secrets: crate::secrets::Secrets,
    /// What happened, in order. Every finished job lands here whether it worked
    /// or not — "we tried and it failed" is exactly what an audit log is for.
    journal: Arc<Mutex<crate::journal::Journal>>,
    /// Copies of what each transfer replaced, so it can be put back.
    snapshots: crate::snapshot::Store,
    /// Poked after every checkpoint so the bus layer can emit `QueueChanged`.
    ///
    /// A `Notify` rather than a zbus handle: the engine has no business knowing
    /// D-Bus exists, and its unit tests construct one without a bus. `main`
    /// owns the connection and does the emitting.
    announce: Arc<Notify>,
    /// The speed-limit buckets, one per host with something running to it.
    limiters: Arc<crate::limit::Shared>,
    /// See [`Deps::emitter`].
    emitter: Option<zbus::object_server::SignalEmitter<'static>>,
}

impl Engine {
    pub fn new(deps: Deps) -> Self {
        Self {
            queue: deps.queue,
            path: deps.path,
            ssh_config: deps.ssh_config,
            wake: deps.wake,
            retry_at: std::sync::Mutex::new(std::collections::HashMap::new()),
            announce: deps.announce,
            secrets: deps.secrets,
            journal: deps.journal,
            snapshots: deps.snapshots,
            limiters: Arc::new(crate::limit::Shared::default()),
            emitter: deps.emitter,
        }
    }

    /// Fetch the old server file if it fits the user's retention limit.
    /// Return the identity of the version actually kept. A fresh stat
    /// after taking the snapshot could describe a different file.
    async fn keep_remote(
        &self,
        t: &mut Box<dyn Transport>,
        remote: &str,
        limit: u64,
        progress: &mut Progress<'_>,
    ) -> Result<(crate::snapshot::Kept, Option<RemoteVersion>), String> {
        use crate::snapshot::Kept;
        let failed = |why: String| {
            format!(
            "Could not keep a copy of {remote}. Nothing was changed. {why} Check permissions and free space before trying again."
        )
        };
        let error = |e: TransportError| match e {
            TransportError::Changed { .. } => owlery_transport::plain(&e),
            _ => failed(owlery_transport::plain(&e)),
        };
        let Some(size) = t.size_if_present(remote).await.map_err(error)? else {
            return Ok((Kept::Nothing, None));
        };
        let changed = || {
            owlery_transport::plain(&TransportError::Changed {
                path: remote.into(),
            })
        };
        if size > limit {
            let version = t.file_version(remote).await.map_err(error)?;
            if version.length() != size {
                return Err(changed());
            }
            return Ok((Kept::TooBig(size), Some(version)));
        }

        let pending = self.snapshots.pending().map_err(|e| {
            failed(format!(
                "The kept-versions folder could not be opened ({e})."
            ))
        })?;
        // Bound this read to the size we agreed to keep. A different
        // file may have appeared since SIZE. Never resume a snapshot.
        let mut output = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(pending.path())
            .await
            .map_err(|e| failed(e.to_string()))?;
        let version = t
            .read_checked(
                remote,
                owlery_transport::ReadCheck::Save(&mut output),
                size,
                progress,
            )
            .await
            .map_err(error)?
            .ok_or_else(changed)?;
        output.sync_all().await.map_err(|e| failed(e.to_string()))?;
        if output
            .metadata()
            .await
            .map_err(|e| failed(e.to_string()))?
            .len()
            != size
        {
            return Err(changed());
        }
        Ok((pending.keep(), Some(version)))
    }

    /// Is the copy we are about to replace still the one that was fetched?
    ///
    /// Answered from the snapshot wherever there is one, which is the trick
    /// that makes this free: `keep_replaced` has just downloaded the
    /// destination so invariant 7 can put it back, and that download *is* the
    /// server's current copy. Nothing else has to be fetched, and nothing has to
    /// be inferred from a size and a timestamp.
    ///
    /// Without a snapshot, hash the incoming bytes directly.
    /// "How much do we keep for an undo" and
    /// "how much will we read to answer a question" are different questions
    /// that happen to share a download, and the first one has a *user's* answer
    /// on it. Somebody who sets "keep replaced files" to zero — a legitimate
    /// choice about their disk — would otherwise find that editing in place had
    /// silently stopped working, with a message about a setting that has
    /// nothing to do with editing. So the check has its own ceiling
    /// ([`MAX_EDIT_CHECK_BYTES`]), which is a bound on a read and not a bound
    /// on what is stored.
    ///
    /// The ways this says no are separate sentences on purpose, because a user
    /// reads them to decide what to do next and only one of them means somebody
    /// else edited the file.
    async fn still_theirs(
        &self,
        t: &mut Box<dyn Transport>,
        kept: &crate::snapshot::Kept,
        expected: &str,
        remote: &str,
        progress: &mut Progress<'_>,
    ) -> Result<Option<RemoteVersion>, String> {
        use crate::snapshot::Kept;
        let name = crate::edit::leaf(remote);
        let (actual, read_version) = match kept {
            Kept::Yes(id) => (crate::edit::digest_of(&self.snapshots.path_of(id)), None),
            // Nothing kept — either it was over the *user's* ceiling, or the
            // ceiling is zero and nothing ever is. Read our own copy.
            Kept::TooBig(_) | Kept::Nothing | Kept::Failed(_) => {
                let (digest, version) = self.digest_remote(t, remote, progress).await?;
                (Some(digest), Some(version))
            }
        };
        match actual {
            Some(actual) if actual == expected => Ok(read_version),
            Some(_) => Err(format!(
                "{name} {} while you were editing — your version has not been sent, and is \
                 still in the working copy",
                crate::edit::STALE_MARKER
            )),
            // We have a copy and cannot read it back. Refusing is the only
            // honest answer: the question was "is it still theirs" and the
            // answer is "we do not know".
            None => Err(format!(
                "could not check whether {name} {} — nothing was sent",
                crate::edit::STALE_MARKER
            )),
        }
    }

    /// Stream an edit check even when the retention ceiling is zero.
    async fn digest_remote(
        &self,
        t: &mut Box<dyn Transport>,
        remote: &str,
        progress: &mut Progress<'_>,
    ) -> Result<(String, RemoteVersion), String> {
        let name = crate::edit::leaf(remote);
        let Ok(size) = t.size_of(remote).await else {
            return Err(format!(
                "{name} is no longer on the server, or could not be read — nothing was sent, \
                 and your version is still in the working copy"
            ));
        };
        if size > MAX_EDIT_CHECK_BYTES {
            return Err(format!(
                "{name} is {size} bytes, which is more than Owlery will read back to check \
                 whether it {} — nothing was sent. Files this big are not what editing in \
                 place is for",
                crate::edit::STALE_MARKER
            ));
        }
        crate::transfer_check::digest_remote(t.as_mut(), remote, size, progress)
            .await
            .map_err(|e| {
                format!(
                    "could not read {name} back to check whether it {}: {} — nothing was sent",
                    crate::edit::STALE_MARKER,
                    owlery_transport::plain(&e)
                )
            })
    }

    /// Write one finished job into the journal.
    async fn record(
        &self,
        job: &crate::queue::Job,
        bytes: u64,
        outcome: crate::journal::Outcome,
        replaced: Option<String>,
    ) -> bool {
        let local = job.local.to_string_lossy().into_owned();
        // The journal records where the bytes *landed* and where they came
        // from, which is the same fact the direction carried — an upload lands
        // on the server — said in the way a delete can also say it.
        let (side, path, from) = match job.op.direction() {
            Some(Direction::Download) => (crate::journal::Side::Local, local, job.remote.clone()),
            _ => (crate::journal::Side::Remote, job.remote.clone(), local),
        };
        let entry = crate::journal::NewEntry::transfer(side, job.host.clone(), path, from)
            .bytes(bytes)
            .outcome(outcome)
            .keeping(replaced);
        self.journal.lock().await.try_record(entry).is_ok()
    }

    /// Write the queue down and say so.
    ///
    /// The two belong together: the moments worth telling a client about are
    /// exactly the moments the state changed enough to persist, so pairing them
    /// means no state can be durable and unannounced. `notify_one` rather than
    /// `notify_waiters` because it keeps a permit — a change that lands while
    /// the emitter is busy must not be the one that goes unreported.
    fn checkpoint(&self, q: &Queue) {
        if let Err(e) = q.save(&self.path) {
            // Logged rather than dropped: the change still happened in memory
            // and is announced, but a restart would not see it.
            tracing::error!("could not save the queue: {e}");
        }
        self.announce.notify_one();
    }

    /// Publish Finishing before a slow server reply. Non-transfer jobs
    /// can have no progress reporter to wake the UI.
    async fn before_request(&self, id: u64, snapshot: Option<String>) -> Result<(), String> {
        self.queue
            .lock()
            .await
            .before_request(&self.path, id, snapshot)?;
        self.announce.notify_one();
        Ok(())
    }

    /// Run until the process stops. Never returns in normal operation.
    ///
    /// Spawns every worker the settings could ever ask for and lets each gate
    /// itself — see the module docs for why that beats a pool that resizes.
    /// The workers share the queue, the retry deadlines and the limiter
    /// buckets, and nothing else: each has its own connection cache, because a
    /// `Transport` is `Send` and not `Sync` and two jobs on one `ssh` session
    /// would interleave two SFTP conversations the client cannot survive.
    pub async fn run(self) {
        {
            let mut q = self.queue.lock().await;
            if q.recover_cancelled_downloads() {
                self.checkpoint(&q);
            }
        }
        let engine = Arc::new(self);
        let workers: Vec<_> = (0..MAX_TRANSFERS_AT_ONCE)
            .map(|index| {
                let engine = Arc::clone(&engine);
                tokio::spawn(async move { engine.work(index).await })
            })
            .collect();
        for worker in workers {
            // A worker only ends by panicking, and a daemon with seven workers
            // is still a daemon — log it and keep the rest.
            if let Err(e) = worker.await {
                tracing::error!("a transfer worker stopped: {e}");
            }
        }
    }

    /// One worker: claim, run, repeat. `index` decides whether it is allowed
    /// to claim at all, against the setting as it stands at that moment.
    async fn work(&self, index: u32) {
        // Held across jobs so a run of transfers to the same host pays for one ssh
        // handshake rather than one each. Dropped as soon as the host changes.
        let mut conn: Option<(String, Box<dyn Transport>)> = None;

        loop {
            // Read per claim, not per start, for the same reason the snapshot
            // ceiling and the speed cap are: a setting is about the next thing
            // the user sees happen. A worker past the count keeps its
            // connection cache warm and its place in the loop; it just does
            // not take anything.
            let settings = owlery_settings::Settings::current();
            let allowed =
                index < settings.transfers_at_once() && !settings.bandwidth_now("").paused;
            let next = if allowed {
                let mut q = self.queue.lock().await;
                let mut n = q.claim_next();
                if n.is_none() && self.requeue_due_retries(&mut q) {
                    n = q.claim_next();
                }
                // Claimed means `Running`, and `Running` is a state worth
                // persisting and announcing before a byte moves — the window
                // draws the row from it.
                if n.is_some() {
                    self.checkpoint(&q);
                }
                n
            } else {
                None
            };

            let Some(id) = next else {
                // Nothing to do. Wake on the next enqueue, or on a timer so a job
                // waiting out its backoff is picked up without anyone poking us.
                // The timer also covers the notification that only reached one
                // of several idle workers: `notify_one` is what the service
                // sends, and a second job enqueued in the same instant is
                // picked up a second later by the next worker to time out.
                tokio::select! {
                    _ = self.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                continue;
            };

            // A connection to the wrong host is worse than no connection.
            if conn.as_ref().is_some_and(|(h, _)| {
                self.queue
                    .try_lock()
                    .ok()
                    .and_then(|q| q.get(id).map(|j| j.host != *h))
                    .unwrap_or(false)
            }) {
                if let Some((_, t)) = conn.take() {
                    let _ = t.close().await;
                }
            }

            conn = self.run_job(id, conn).await;
            let mut q = self.queue.lock().await;
            if q.release_worker(id) {
                self.checkpoint(&q);
            }
            self.wake.notify_waiters();
        }
    }

    /// Move `Failed` jobs that have waited long enough back to `Queued`.
    ///
    /// Returns whether anything changed. The backoff deadline lives in memory, so
    /// a restart retries a failed job immediately — which is the right call: a
    /// restart is itself evidence that something changed.
    fn requeue_due_retries(&self, q: &mut Queue) -> bool {
        let now = Instant::now();
        let due: Vec<u64> = q
            .jobs()
            .filter_map(|j| {
                // `will_be_retried` rather than the attempt count spelled out
                // again: the window asks the same question through `JobView`,
                // and two copies of "is this failure final" that disagreed would
                // have the engine retrying jobs the user had already been told
                // were lost.
                if !j.will_be_retried() {
                    return None;
                }
                let ready = self
                    .retry_at
                    .lock()
                    .ok()
                    .and_then(|m| m.get(&j.id).copied())
                    .is_none_or(|t| t <= now);
                ready.then_some(j.id)
            })
            .collect();
        if let Ok(mut m) = self.retry_at.lock() {
            for id in &due {
                m.remove(id);
            }
        }
        for id in &due {
            q.set_state(*id, JobState::Queued);
        }
        !due.is_empty()
    }

    async fn run_job(
        &self,
        id: u64,
        conn: Option<(String, Box<dyn Transport>)>,
    ) -> Option<(String, Box<dyn Transport>)> {
        // Already `Running`: the claim marked it, under the lock that found
        // it. Cloned out so the queue is not held across the transfer.
        let Some(mut job) = self.queue.lock().await.get(id).cloned() else {
            return conn;
        };
        // Wake the other workers: there may be more behind this one, and a
        // notification that reached only this worker would leave them on
        // their timers.
        self.wake.notify_waiters();

        // Reconnect only if we do not already hold a session to this host.
        let mut transport = match conn {
            Some((host, t)) if host == job.host && t.reusable() => Some((host, t)),
            other => {
                if let Some((_, t)) = other {
                    let _ = t.close().await;
                }
                // Older persisted jobs can predate endpoint canonicalization.
                // Forget the exact key used by password_for/open_transport.
                let credential_tag = Target {
                    host: job.host.clone(),
                    config_file: None,
                }
                .canonical_host()
                .unwrap_or_else(|_| job.host.clone());
                let served_before = self.secrets.served(&credential_tag).await;
                let connected = tokio::select! {
                    result = self.open_transport(&job.host, id) => Some(result),
                    () = self.wait_job_stopped(id) => None,
                };
                let connected = connected?;
                match connected {
                    Ok(t) => Some((job.host.clone(), t)),
                    Err(reason) => {
                        // A timeout after authentication is indistinguishable
                        // from rejection. Reprompt only if an answer was used,
                        // without erasing a saved password.
                        if self
                            .secrets
                            .retry_after(&credential_tag, served_before)
                            .await
                        {
                            tracing::info!(host = %job.host, "will ask again after a failed connection");
                        }
                        self.fail(id, &reason).await;
                        return None;
                    }
                }
            }
        };

        let (host, t) = transport.as_mut().expect("connected above");
        self.discard_abandoned(host, t).await;
        if !self.queue.lock().await.is_running(id) {
            return transport;
        }

        // The jobs that move no bytes. They share the queue with transfers on
        // purpose: they need the same ssh session, and putting them here means
        // they get retries, cancellation and a row the user can watch without a
        // second mechanism that would have to grow all three again.
        if job.op.direction().is_none() {
            match self.run_operation(id, &job, t).await {
                Ok(()) => {
                    let mut q = self.queue.lock().await;
                    q.set_state(id, JobState::Done);
                    self.checkpoint(&q);
                }
                Err(reason) => {
                    // Stopped, not failed: the user paused it or cancelled it
                    // while it ran. Whatever they set is left as it is. Treating
                    // this as a failure overwrote `Paused` with `Failed`, and the
                    // retry two seconds later performed the delete the user had
                    // just stopped (2026-12-09). The session is fine.
                    if !self.queue.lock().await.is_running(id) {
                        tracing::info!(id, "operation stopped: {reason}");
                        self.wake.notify_waiters();
                        return transport;
                    }
                    if matches!(job.op, crate::queue::Op::Delete)
                        && !self
                            .queue
                            .lock()
                            .await
                            .get(id)
                            .is_some_and(|j| j.dispatched)
                    {
                        // A failed snapshot is not permission to automatically
                        // delete whoever owns the name on a subsequent attempt.
                        self.refuse(id, reason).await;
                    } else {
                        self.fail(id, &reason).await;
                    }
                    // A dead session cannot be reused for the next job.
                    if let Some((_, t)) = transport.take() {
                        let _ = t.close().await;
                    }
                    return None;
                }
            }
            self.wake.notify_waiters();
            let _ = host;
            return transport;
        }

        // Pin the local name before the transfer, including an upload
        // source that a move will eventually remove.
        let download = job.op.direction() == Some(Direction::Download);
        let local_before = if download || job.op.removes_source() {
            match crate::limit::blocking(|| LocalVersion::read(&job.local)) {
                Ok(version) => version,
                Err(e) => {
                    self.fail(id, &format!("Could not check {}: {e}", job.local.display()))
                        .await;
                    return transport;
                }
            }
        } else {
            None
        };

        // A retry can restart a copy, but a move must still refer to the
        // original the user chose. Do not adopt a replacement as its source.
        let mut remote_size = None;
        if job.op.removes_source() {
            let source = if download {
                let version = match t.file_version(&job.remote).await {
                    Ok(version) => version,
                    Err(e) => {
                        self.fail(
                            id,
                            &format!(
                                "Could not check the original. {}",
                                owlery_transport::plain(&e)
                            ),
                        )
                        .await;
                        return None;
                    }
                };
                remote_size = Some(version.length());
                MoveSource::Remote(version.fingerprint())
            } else {
                MoveSource::Local(local_before)
            };
            let mut q = self.queue.lock().await;
            if !q.is_running(id) {
                return transport;
            }
            if source == MoveSource::Local(None) || !q.remember_move_source(id, source) {
                q.give_up(id, "The original changed or could not be verified. Nothing was moved. Refresh both folders and start a new move.".into());
                self.checkpoint(&q);
                self.wake.notify_waiters();
                return transport;
            }
            job.move_source = Some(source);
        }

        // Learn the size before moving anything, so a client can draw a bar
        // instead of a running total. Best effort on purpose: a server that will
        // not report a size is a reason for a vaguer progress display, never a
        // reason to refuse the transfer. `bytes_total` simply stays unknown, and
        // the wire format already has a word for that.
        let total = match job.op.direction() {
            Some(Direction::Download) if remote_size.is_some() => remote_size,
            Some(Direction::Download) => t.size_of(&job.remote).await.ok(),
            _ => tokio::fs::metadata(&job.local).await.ok().map(|m| m.len()),
        };
        if let Some(total) = total {
            let mut q = self.queue.lock().await;
            q.set_progress(id, job.bytes_done, Some(total));
            self.checkpoint(&q);
        }

        let bytes = Arc::new(AtomicU64::new(job.bytes_done));
        let stop = Arc::new(AtomicBool::new(false));
        // The cap this job runs under. Read here rather than at startup, for the
        // same reason as the snapshot ceiling above: someone who has just turned
        // a limit down means it about the transfer they are watching. The
        // reporter keeps it current from there.
        let cap = Arc::new(AtomicU64::new(crate::limit::current_for(&job.host)));
        let scheduled_pause = Arc::new(AtomicBool::new(
            owlery_settings::Settings::current()
                .bandwidth_now(&job.host)
                .paused,
        ));

        // The progress callback is synchronous and cannot await, so it talks to
        // the queue through two atomics instead of a lock it could not take.
        let reporter = Reporter(self.spawn_reporter(
            id,
            Arc::clone(&bytes),
            Arc::clone(&stop),
            job.host.clone(),
            Arc::clone(&cap),
            Arc::clone(&scheduled_pause),
        ));

        // Object-store commit relays move additional bytes without creating a
        // larger logical user file. Charge both legs to the same host bucket,
        // but keep the queue's completed-byte count at the actual source size.
        let relay_bytes = Arc::new(AtomicU64::new(0));
        let relay_lease = self.limiters.join(&job.host, Instant::now());
        let mut relay = paced_progress(
            relay_bytes,
            Arc::clone(&stop),
            Arc::clone(&cap),
            relay_lease,
            Arc::clone(&scheduled_pause),
        );

        // Before anything is replaced. A snapshot taken after the rename would
        // be a snapshot of the new file, which is the one thing it must not be.
        let guard = match &job.op {
            crate::queue::Op::Transfer {
                only_if_unchanged, ..
            } => only_if_unchanged.as_deref(),
            _ => unreachable!("non-transfers returned above"),
        };
        // Downloads snapshot at commit. A free name is never ours to
        // read or replace, even if a file has since appeared there.
        let adding = guard.is_some_and(crate::queue::expects_free_name);
        if guard.is_some() && !reviewed_parent(t.as_mut(), &job.remote).await {
            self.refuse(id, "The server's parent folder changed or could not be verified. Refresh both folders before trying again.".into()).await;
            return transport;
        }
        let (mut kept, previous) = if download || adding {
            (crate::snapshot::Kept::Nothing, None)
        } else {
            // Pace the recovery read without counting it as uploaded data.
            let limit = owlery_settings::Settings::current().keep_replaced_bytes();
            match self.keep_remote(t, &job.remote, limit, &mut relay).await {
                Ok(kept) => kept,
                Err(reason) => {
                    self.refuse(id, reason).await;
                    return transport;
                }
            }
        };
        if let crate::snapshot::Kept::TooBig(size) = kept {
            tracing::info!(
                id,
                size,
                "too large to keep a previous version — this one cannot be undone"
            );
        }
        let mut replaced = kept.id();
        // Preserve the first snapshot across every attempt. Even when a
        // non-atomic server lost the original, Undo still needs its bytes.
        if let Some(earlier) = job.kept_earlier.clone() {
            if matches!(kept, crate::snapshot::Kept::Nothing) && self.snapshots.has(&earlier) {
                tracing::info!(
                    id,
                    "the destination is gone; using the copy an earlier attempt kept"
                );
                replaced = Some(earlier);
            } else if replaced.as_deref() != Some(earlier.as_str()) {
                // A retry must not turn Replace into permission to
                // overwrite a different writer's file at the same path.
                let unchanged = crate::limit::blocking(|| {
                    let prior = crate::edit::digest_of(&self.snapshots.path_of(&earlier));
                    let now = replaced
                        .as_ref()
                        .and_then(|id| crate::edit::digest_of(&self.snapshots.path_of(id)));
                    prior.is_some() && prior == now
                });
                if !unchanged {
                    if let Some(now) = replaced.take() {
                        self.snapshots.forget(&now);
                    }
                    let reason = "The destination changed between attempts. Check both folders before starting a new upload. A previous version may be available in History.".to_owned();
                    let mut q = self.queue.lock().await;
                    if q.is_running(id) {
                        q.require_review(id, reason.clone());
                        self.checkpoint(&q);
                        drop(q);
                        self.record(
                            &job,
                            job.bytes_done,
                            crate::journal::Outcome::Unconfirmed { reason },
                            Some(earlier),
                        )
                        .await;
                    }
                    self.wake.notify_waiters();
                    return transport;
                }
                // The copies agree. Keep the one the queue already
                // references so a second Pause never discards it.
                if let Some(now) = replaced.take() {
                    self.snapshots.forget(&now);
                }
                kept = crate::snapshot::Kept::Yes(earlier.clone());
                replaced = Some(earlier);
            }
        }

        if guard.is_none() {
            let initial = if download {
                Some(InitialDestination::Local(local_before))
            } else if replaced.is_some() {
                None // The retained version is stronger than a size check.
            } else if let Some(version) = previous {
                Some(InitialDestination::Remote(version.fingerprint()))
            } else {
                Some(InitialDestination::RemoteAbsent)
            };
            let mut q = self.queue.lock().await;
            if job.initial_destination.is_some() && job.initial_destination != initial {
                if let Some(snapshot) = replaced.take() {
                    self.snapshots.forget(&snapshot);
                }
                if q.is_running(id) {
                    q.require_review(id, "The destination changed between attempts. Nothing was replaced. Refresh both folders and start a new transfer.".into());
                    self.checkpoint(&q);
                }
                self.wake.notify_waiters();
                return transport;
            }
            if !q.remember_destination(id, initial, replaced.clone()) {
                if let Some(snapshot) = replaced {
                    self.snapshots.forget(&snapshot);
                }
                return transport;
            }
            job.initial_destination = initial;
            job.kept_earlier.clone_from(&replaced);
        }

        // The one precondition a transfer can carry, and the reason the snapshot
        // above is taken before this rather than after: `kept` *is* the server's
        // current copy, already on local disk, so asking whether it is still the
        // one an edit session fetched costs a hash and no round trip at all.
        if let Some(expected) = guard {
            let checked = if adding {
                crate::automation::check_absent(t.as_mut(), &job).await
            } else if job.op.direction() == Some(Direction::Download) {
                crate::automation::check_local_digest(&job.local, expected)
            } else {
                self.still_theirs(t, &kept, expected, &job.remote, &mut relay)
                    .await
                    .map(|_| ())
            };
            if let Err(reason) = checked {
                // Nothing was replaced, so nothing is being kept. Left in the
                // store it would be a copy of the server's file per refused
                // save, and `prune` only runs at startup — the same argument
                // `Store::forget` makes for the refused-delete path.
                self.forget_attempt(&job, &mut replaced);
                // Given up rather than failed: no number of retries will make
                // the server's copy go back to what it was, so a plain failure
                // would be a loop that fails identically five times and then
                // says the same thing. The user's work is untouched — it is in
                // the working copy, which nothing here has written to.
                let mut q = self.queue.lock().await;
                if q.is_running(id) {
                    q.give_up(id, reason.clone());
                }
                if let Some(stage) = &job.local_staging {
                    stage.discard(&job.local);
                    q.set_local_staging(id, None);
                }
                self.checkpoint(&q);
                drop(q);
                tracing::warn!(id, remote = %job.remote, "refused a save: {reason}");
                if let Some(stage) = &job.remote_staging {
                    Self::discard_remote_stage(t, stage).await;
                }
                self.wake.notify_waiters();
                return transport;
            }
        }

        let mut commit_refused = None;
        let outcome = {
            let lease = self.limiters.join(&job.host, Instant::now());
            let mut progress = paced_progress(
                Arc::clone(&bytes),
                Arc::clone(&stop),
                Arc::clone(&cap),
                lease,
                Arc::clone(&scheduled_pause),
            );
            match job.op.direction() {
                Some(Direction::Download) => {
                    let stage = {
                        let mut q = self.queue.lock().await;
                        crate::download_stage::DownloadStage::prepare(&mut q, &self.path, id)
                    };
                    match stage {
                        Ok(None) => {
                            drop(reporter);
                            return transport;
                        }
                        Err(e) => Err(TransportError::Transfer {
                            path: job.local.display().to_string(),
                            source: e.into(),
                        }),
                        Ok(Some((mut record, directory))) => {
                            let staged = directory.file();
                            let new_copy = local_before.is_none()
                                && guard.is_none()
                                && !job.op.removes_source();
                            let reconnect = new_copy && record.reconnecting(&directory);
                            // Even if a crash left a completed "file", ask the
                            // transport again: its source might have changed.
                            let mut downloaded =
                                t.download(&job.remote, &staged, &mut progress).await;
                            // A dropped connection on the first, uninterrupted
                            // attempt can resume an addition without downloading
                            // the whole file again. Never extend this to a move,
                            // a replacement, a paused job or an older partial.
                            if new_copy
                                && job.local_staging.is_none()
                                && matches!(downloaded, Err(TransportError::Transfer { .. }))
                            {
                                let mut q = self.queue.lock().await;
                                if q.is_running(id) {
                                    record.remember_cut(&directory);
                                    q.set_local_staging(id, Some(record.clone()));
                                }
                            }
                            let comparison = match &downloaded {
                                Ok(done) if done.resumed_from > 0 && !reconnect => {
                                    compare_download(t.as_mut(), &job.remote, &directory, done.total, &mut relay)
                                        .await.map(Some).map_err(|reason| format!(
                                            "Could not verify the resumed download. Nothing was replaced. {reason}"
                                        ))
                                }
                                _ => Ok(None),
                            };
                            if downloaded.is_ok()
                                && guard.is_some()
                                && !reviewed_parent(t.as_mut(), &job.remote).await
                            {
                                downloaded = Err(TransportError::Changed {
                                    path: job.remote.clone(),
                                });
                            }
                            if let Ok(done) = &downloaded {
                                // Hashing and keeping the file about to be
                                // replaced can take minutes on a big one, so
                                // it happens before the queue lock. Under the
                                // lock, every List and Cancel would wait.
                                let keep =
                                    owlery_settings::Settings::current().keep_replaced_bytes();
                                let prepared = crate::limit::blocking(|| {
                                    let compared = comparison?;
                                    prepare_download(
                                        &self.snapshots,
                                        &job.local,
                                        guard,
                                        local_before,
                                        keep,
                                    )
                                    .map(|prepared| (compared, prepared))
                                });
                                let mut q = self.queue.lock().await;
                                if !q.is_running(id) {
                                    if let Ok((_, prepared)) = prepared {
                                        prepared.discard(&self.snapshots);
                                    }
                                    drop(q);
                                    drop(reporter);
                                    return transport;
                                }
                                q.set_progress(id, done.total, Some(done.total));
                                // Held under the queue lock on purpose, so a
                                // Cancel cannot land between the check above
                                // and the replace.
                                match crate::limit::blocking(|| {
                                    let (compared, prepared) = prepared?;
                                    let check_stage = || {
                                        if let Some(version) = compared {
                                            if !LocalVersion::read(&staged)
                                                .is_ok_and(|now| now == Some(version))
                                            {
                                                return Err("The download changed during verification. Refresh and try again.".into());
                                            }
                                        }
                                        record
                                            .open(&job.local)
                                            .and_then(|dir| dir.check_files())
                                            .map_err(|e| e.to_string())
                                    };
                                    prepared.publish(
                                        &self.snapshots,
                                        &staged,
                                        &job.local,
                                        |snapshot| {
                                            check_stage()?;
                                            q.before_request(&self.path, id, snapshot)?;
                                            check_stage()
                                        },
                                    )
                                }) {
                                    Ok(kept) => {
                                        replaced = kept;
                                        self.announce.notify_one();
                                    }
                                    Err(reason) => {
                                        // Both local operations fail without
                                        // publishing anything. A retry is safe.
                                        q.not_committed(id);
                                        q.set_kept_earlier(id, None);
                                        commit_refused = Some(reason);
                                    }
                                }
                                record.discard(&job.local);
                                q.set_local_staging(id, None);
                            }
                            downloaded
                        }
                    }
                }
                _ => {
                    match self
                        .staged_upload(
                            &job,
                            t,
                            guard,
                            &kept,
                            (&mut progress, &mut relay),
                            &mut replaced,
                        )
                        .await
                    {
                        Ok(done) => Ok(done),
                        Err(GuardedUploadError::Transport(e)) => Err(e),
                        Err(GuardedUploadError::Unconfirmed(reason)) => {
                            drop(reporter);
                            self.record(
                                &job,
                                bytes.load(Ordering::Relaxed),
                                crate::journal::Outcome::Unconfirmed {
                                    reason: reason.clone(),
                                },
                                replaced,
                            )
                            .await;
                            self.fail(id, &reason).await;
                            // The connection may still carry a delayed reply.
                            return None;
                        }
                        Err(GuardedUploadError::Refused(reason)) => {
                            commit_refused = Some(reason);
                            Err(TransportError::Interrupted {
                                path: job.remote.clone(),
                                bytes_done: bytes.load(Ordering::Relaxed),
                            })
                        }
                    }
                }
            }
        };
        // The final verification read still obeys bandwidth limits.
        let removal = match &outcome {
            Ok(done) if commit_refused.is_none() && job.op.removes_source() => Some(
                self.remove_source(&job, t, local_before, done.total, &mut relay)
                    .await,
            ),
            _ => None,
        };
        drop(reporter);
        if let Some(reason) = commit_refused {
            let mut q = self.queue.lock().await;
            // The final read may itself have been stopped by Pause.
            // A late error must not undo Pause or a subsequent Resume.
            if q.is_running(id) {
                q.give_up(id, reason);
            }
            self.checkpoint(&q);
            self.wake.notify_waiters();
            return transport;
        }

        match outcome {
            Ok(done) => {
                // A move removes the source, and only here — after the far end
                // has been verified and renamed into place. Doing it any
                // earlier, or anywhere else, is how a move becomes a delete
                // with extra steps.
                let moved = if let Some(result) = removal {
                    match result {
                        Ok(()) => true,
                        Err(reason) => {
                            // The copy is committed. The source may still be
                            // there or the server may have lost the reply.
                            let mut q = self.queue.lock().await;
                            q.set_progress(id, done.total, Some(done.total));
                            let reason = if job.op.direction() == Some(Direction::Upload)
                                && local_before.is_some()
                                && LocalVersion::read(&job.local)
                                    .is_ok_and(|now| now == local_before)
                            {
                                format!("Copied, but the original is still there. {reason}")
                            } else if job.op.direction() == Some(Direction::Download) {
                                format!(
                                    "Copied. Check the server original before retrying. {reason}"
                                )
                            } else {
                                format!("Copied, but Owlery could not confirm removal of the original. Check both folders. {reason}")
                            };
                            q.require_review(id, reason.clone());
                            self.checkpoint(&q);
                            drop(q);
                            self.record(
                                &job,
                                done.total,
                                crate::journal::Outcome::Unconfirmed { reason },
                                replaced,
                            )
                            .await;
                            tracing::warn!(id, "moved the bytes but could not remove the source");
                            self.wake.notify_waiters();
                            return None;
                        }
                    }
                } else {
                    false
                };

                // Preserve the reference to the previous version before
                // clearing the queue's durable copy of that reference.
                let has_previous = replaced.is_some();
                let recorded = if moved {
                    self.record_move(&job, done.total, replaced).await
                } else {
                    self.record(&job, done.total, crate::journal::Outcome::Done, replaced)
                        .await
                };
                {
                    let mut q = self.queue.lock().await;
                    q.set_progress(id, done.total, Some(done.total));
                    if has_previous && !recorded {
                        q.require_review(id, HISTORY_FAILED.into());
                    } else {
                        q.set_state(id, JobState::Done);
                    }
                    self.checkpoint(&q);
                }
                if done.resumed_from > 0 {
                    tracing::info!(id, resumed_from = done.resumed_from, "finished (resumed)");
                } else {
                    tracing::info!(id, bytes = done.total, moved, "finished");
                }
            }
            // Asked to stop, not a failure. Whatever the UI set the job to —
            // Paused, or removed by Cancel — is left exactly as it was, and the
            // .filepart is a resume point.
            Err(TransportError::Interrupted { .. }) => {
                let bytes_done = bytes.load(Ordering::Relaxed);
                let removed = {
                    let mut q = self.queue.lock().await;
                    q.set_progress(id, bytes_done, None);
                    self.checkpoint(&q);
                    q.get(id).is_none()
                };
                tracing::info!(id, bytes_done, removed, "interrupted");
                // Manual uploads keep their original reference across
                // pauses. Reviewed uploads have a durable precondition,
                // and take a fresh snapshot immediately before commit.
                if removed {
                    if let Some(kept) = replaced.take() {
                        self.snapshots.forget(&kept);
                    }
                } else {
                    self.forget_attempt(&job, &mut replaced);
                }
            }
            Err(e) => {
                // Two readers, two strings. The queue row and the journal get a
                // sentence the user can act on; the log keeps the cause chain,
                // which is the only thing a bug report can be chased with.
                tracing::warn!(cause = %describe(&e), "transport failure");
                let reason = owlery_transport::plain(&e);
                self.record(
                    &job,
                    bytes.load(Ordering::Relaxed),
                    crate::journal::Outcome::Failed {
                        reason: reason.clone(),
                    },
                    // Recorded as `None` so the journal never offers an undo
                    // for something that did not happen.
                    None,
                )
                .await;
                self.forget_attempt(&job, &mut replaced);
                if matches!(e, TransportError::Changed { .. }) {
                    self.refuse(id, reason).await;
                } else {
                    self.fail(id, &reason).await;
                }
                // A dead session cannot be reused for the next job.
                if let Some((_, t)) = transport.take() {
                    let _ = t.close().await;
                }
                return None;
            }
        }
        self.wake.notify_waiters();
        let _ = host;
        transport
    }

    /// Only temporary copies belong to the current attempt. In particular
    /// a second pause, refusal or timeout cannot discard the original copy
    /// that a subsequent retry will compare and an eventual Undo will need.
    fn forget_attempt(&self, job: &crate::queue::Job, replaced: &mut Option<String>) {
        if let Some(current) = replaced
            .take()
            .filter(|id| Some(id) != job.kept_earlier.as_ref())
        {
            self.snapshots.forget(&current);
        }
    }

    /// A private name is persisted before the first remote write. A restart
    /// resumes only this job's scratch file; it never resumes into a final
    /// destination or guesses which hidden files belong to us.
    async fn remote_stage(
        &self,
        job: &crate::queue::Job,
        t: &mut Box<dyn Transport>,
    ) -> Result<String, String> {
        let stage = if let Some(stage) = &job.remote_staging {
            let parent = job
                .remote
                .rsplit_once('/')
                .map(|(p, _)| if p.is_empty() { "/" } else { p })
                .ok_or("The stored upload destination has no parent folder.")?;
            if upload_stage_parent(stage) != Some(parent)
                || !t
                    .realpath(parent)
                    .await
                    .is_ok_and(|p| p.trim_end_matches('/') == parent.trim_end_matches('/'))
            {
                return Err("The private upload folder changed. Review the destination and start a new upload.".into());
            }
            stage.clone()
        } else {
            let random = tempfile::Builder::new()
                .prefix(".owlery-upload-")
                .rand_bytes(REMOTE_STAGING_RANDOM_BYTES)
                .tempfile()
                .map_err(|e| format!("Could not allocate upload staging: {e}"))?;
            let name = random
                .path()
                .file_name()
                .expect("temporary file name")
                .to_string_lossy();
            let parent =
                job.remote
                    .rsplit_once('/')
                    .map_or(".", |(p, _)| if p.is_empty() { "/" } else { p });
            let canonical = t
                .realpath(parent)
                .await
                .map_err(|e| owlery_transport::describe(&e))?;
            if !parent.starts_with('/')
                || canonical.trim_end_matches('/') != parent.trim_end_matches('/')
            {
                return Err("The server destination folder is not its reviewed canonical path; nothing was replaced".into());
            }
            let parent = canonical;
            let entries = t
                .list_dir(&parent)
                .await
                .map_err(|e| owlery_transport::describe(&e))?;
            if entries
                .iter()
                .any(|e| e.name == name || e.name == format!("{name}.filepart"))
            {
                return Err(
                    "The private upload staging name is already in use; retry the transfer".into(),
                );
            }
            format!("{}/{name}", parent.trim_end_matches('/'))
        };
        let mut q = self.queue.lock().await;
        if !q.is_running(job.id) {
            return Err("The upload was stopped before staging".into());
        }
        q.set_remote_staging(job.id, stage.clone());
        q.save(&self.path)
            .map_err(|e| format!("Could not record the private upload staging path: {e}"))?;
        Ok(stage)
    }

    async fn discard_remote_stage(t: &mut Box<dyn Transport>, stage: &str) -> bool {
        // Only these exact, recorded names are ours. Reconfirm the parent:
        // a previous directory might now be a link elsewhere.
        let Some(parent) = upload_stage_parent(stage) else {
            return false;
        };
        if !matches!(tokio::time::timeout(Duration::from_secs(5), t.realpath(parent)).await,
            Ok(Ok(p)) if p.trim_end_matches('/') == parent.trim_end_matches('/'))
        {
            return false;
        }
        let mut removed = true;
        for path in [stage.to_owned(), format!("{stage}.filepart")] {
            let discard = async {
                match t.remove_file(&path).await {
                    Ok(()) => true,
                    Err(e) if e.reason() == owlery_transport::Reason::NotFound => true,
                    // FTP uses the same 550 for absence and denial.
                    Err(e) if e.reason() == owlery_transport::Reason::Refused => {
                        matches!(t.size_if_present(&path).await, Ok(None))
                    }
                    Err(_) => false,
                }
            };
            match tokio::time::timeout(Duration::from_secs(5), discard).await {
                Ok(done) => removed &= done,
                Err(_) => return false,
            }
        }
        Self::discard_partial(t, &format!("{stage}.filepart")).await && removed
    }

    /// What an abandoned upload left that no listing shows — an object
    /// store's unfinished multipart upload, billed and invisible. A no-op on
    /// a filesystem, where the `.filepart` is a file the user can see.
    async fn discard_partial(t: &mut Box<dyn Transport>, staged: &str) -> bool {
        match tokio::time::timeout(Duration::from_secs(15), t.discard_partial_upload(staged)).await
        {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                tracing::warn!(staged, cause = %describe(&e), "could not discard an abandoned upload");
                false
            }
            Err(_) => {
                tracing::warn!(staged, "timed out discarding an abandoned upload");
                false
            }
        }
    }

    /// Discard what uploads removed from the queue left on `host`, now that
    /// there is a session to it. See `queue::Abandoned`.
    async fn discard_abandoned(&self, host: &str, t: &mut Box<dyn Transport>) {
        let taken = self.queue.lock().await.take_abandoned(host);
        if taken.is_empty() {
            return;
        }
        for entry in taken {
            let removed = match (entry.private_job, entry.staged.strip_suffix(".filepart")) {
                (Some(_), Some(stage)) => Self::discard_remote_stage(t, stage).await,
                // Legacy records authorize multipart cleanup only.
                _ => Self::discard_partial(t, &entry.staged).await,
            };
            if !removed {
                tracing::warn!(
                    host,
                    "could not clean up a cancelled upload, will try again"
                );
            }
            let mut q = self.queue.lock().await;
            q.finish_cleanup(&entry, removed);
            self.checkpoint(&q);
        }
    }

    async fn check_upload_target(
        &self,
        t: &mut Box<dyn Transport>,
        job: &crate::queue::Job,
        target: &UploadTarget<'_>,
        replaced: &mut Option<String>,
        relay: &mut Progress<'_>,
    ) -> Result<Option<RemoteVersion>, String> {
        let changed = "The server file changed during the upload. Nothing was replaced. Refresh and review the destination.";
        match target {
            UploadTarget::Add { ftp } => {
                if *ftp
                    && t.size_if_present(&job.remote)
                        .await
                        .map_err(|e| owlery_transport::plain(&e))?
                        .is_some()
                {
                    return Err(
                        "The FTP destination already exists. Refresh and choose another name."
                            .to_owned(),
                    );
                }
                crate::automation::check_absent(t.as_mut(), job)
                    .await
                    .map(|()| None)
            }
            UploadTarget::Reviewed(expected) => {
                let limit = owlery_settings::Settings::current().keep_replaced_bytes();
                let (kept, version) = self.keep_remote(t, &job.remote, limit, relay).await?;
                *replaced = kept.id();
                let read = self
                    .still_theirs(t, &kept, expected, &job.remote, relay)
                    .await?;
                Ok(Some(read.or(version).ok_or(changed)?))
            }
            UploadTarget::Saved(id) => {
                let saved = self.snapshots.path_of(id);
                let version = LocalVersion::read(&saved).ok().flatten().ok_or(changed)?;
                let (_, verified) = crate::transfer_check::verify_remote(
                    t.as_mut(),
                    &job.remote,
                    &saved,
                    version.length(),
                    relay,
                )
                .await
                .map_err(|e| {
                    format!(
                        "Could not verify the previous server version. Nothing was replaced. {e}"
                    )
                })?;
                Ok(Some(verified))
            }
            // The user chose a retention ceiling. Do not download a file
            // above that limit just to compare it, but refuse known changes.
            UploadTarget::Unretained => {
                let version = t
                    .file_version(&job.remote)
                    .await
                    .map_err(|e| owlery_transport::plain(&e))?;
                if job.initial_destination
                    != Some(InitialDestination::Remote(version.fingerprint()))
                {
                    return Err(changed.into());
                }
                Ok(Some(version))
            }
        }
    }

    async fn staged_upload(
        &self,
        job: &crate::queue::Job,
        t: &mut Box<dyn Transport>,
        guard: Option<&str>,
        before: &crate::snapshot::Kept,
        progress: (&mut Progress<'_>, &mut Progress<'_>),
        replaced: &mut Option<String>,
    ) -> Result<owlery_transport::Transferred, GuardedUploadError> {
        let (progress, relay) = progress;
        let target = UploadTarget::for_job(&job.host, guard, before);
        let source = crate::limit::blocking(|| crate::transfer_check::open_source(&job.local))
            .map_err(|e| {
                GuardedUploadError::Refused(format!(
                "Could not open {}. Choose a regular file in its original folder and retry. {e}",
                job.local.display()
            ))
            })?;
        if let Err(reason) = t.check_upload(!matches!(target, UploadTarget::Add { .. })) {
            self.forget_attempt(job, replaced);
            return Err(GuardedUploadError::Refused(reason.to_owned()));
        }
        let stage = match self.remote_stage(job, t).await {
            Ok(stage) => stage,
            // Paused or cancelled before staging began: a stop, which the
            // caller leaves as the user set it, not a refusal that gives the
            // job up for good.
            Err(_) if !self.queue.lock().await.is_running(job.id) => {
                return Err(GuardedUploadError::Transport(TransportError::Interrupted {
                    path: job.remote.clone(),
                    bytes_done: 0,
                }))
            }
            Err(reason) => return Err(GuardedUploadError::Refused(reason)),
        };
        let done = match t
            .upload_with_commit_progress(
                &crate::download_stage::fd_path(&source),
                &stage,
                progress,
                relay,
            )
            .await
        {
            Ok(done) => done,
            Err(error) => {
                let removed = self.queue.lock().await.get(job.id).is_none();
                if removed {
                    Self::discard_remote_stage(t, &stage).await;
                }
                return Err(GuardedUploadError::Transport(error));
            }
        };
        let state = self.queue.lock().await.get(job.id).map(|j| j.state.clone());
        if state != Some(JobState::Running) {
            if state.is_none() {
                Self::discard_remote_stage(t, &stage).await;
            }
            return Err(GuardedUploadError::Transport(TransportError::Interrupted {
                path: job.remote.clone(),
                bytes_done: done.total,
            }));
        }
        if matches!(target, UploadTarget::Reviewed(_)) {
            // Re-check a reviewed edit against the version we would
            // replace now, not one fetched before a long upload.
            self.forget_attempt(job, replaced);
        }
        let previous = {
            let activity = Notify::new();
            let mut progress = reporting_activity(&activity, relay);
            let Some(checked) = while_active(&activity, async {
                if done.resumed_from > 0 {
                    // The server may have changed the private partial
                    // while the job was paused. Verify it before publishing.
                    crate::transfer_check::verify_remote(
                        t.as_mut(),
                        &stage,
                        &job.local,
                        done.total,
                        &mut progress,
                    )
                    .await
                    .map_err(|reason| {
                        format!(
                            "Could not verify the resumed upload. Nothing was replaced. {reason}"
                        )
                    })?;
                }
                self.check_upload_target(t, job, &target, replaced, &mut progress)
                    .await
            })
            .await
            else {
                // Slow, not refused: nothing was replaced, and a retry may well
                // get through, so this goes to the ordinary retries rather than
                // giving the job up.
                self.forget_attempt(job, replaced);
                Self::discard_remote_stage(t, &stage).await;
                return Err(GuardedUploadError::Transport(TransportError::Transfer {
                    path: job.remote.clone(),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the server did not answer the final upload check in time; nothing was \
                     replaced",
                    )),
                }));
            };
            match checked {
                Ok(previous) => previous,
                Err(reason) => {
                    self.forget_attempt(job, replaced);
                    Self::discard_remote_stage(t, &stage).await;
                    return Err(GuardedUploadError::Refused(reason));
                }
            }
        };
        let state = self.queue.lock().await.get(job.id).map(|j| j.state.clone());
        if state != Some(JobState::Running) {
            self.forget_attempt(job, replaced);
            if state.is_none() {
                Self::discard_remote_stage(t, &stage).await;
            }
            return Err(GuardedUploadError::Transport(TransportError::Interrupted {
                path: job.remote.clone(),
                bytes_done: done.total,
            }));
        }
        let parent = job
            .remote
            .rsplit_once('/')
            .map_or(".", |(p, _)| if p.is_empty() { "/" } else { p });
        let staged_parent = stage
            .rsplit_once('/')
            .map_or(".", |(p, _)| if p.is_empty() { "/" } else { p });
        let resolved = tokio::time::timeout(Duration::from_secs(10), t.realpath(parent)).await;
        if !matches!(resolved, Ok(Ok(ref actual)) if actual.trim_end_matches('/') == staged_parent.trim_end_matches('/'))
        {
            self.forget_attempt(job, replaced);
            Self::discard_remote_stage(t, &stage).await;
            return Err(GuardedUploadError::Refused("The server destination folder changed or could not be verified; nothing was replaced".into()));
        }
        let request = self.before_request(job.id, replaced.clone()).await;
        if let Err(reason) = request {
            if !self.queue.lock().await.is_running(job.id) {
                return Err(GuardedUploadError::Transport(TransportError::Interrupted {
                    path: job.remote.clone(),
                    bytes_done: done.total,
                }));
            }
            Self::discard_remote_stage(t, &stage).await;
            return Err(GuardedUploadError::Refused(reason));
        }
        let destination = format!(
            "{}/{}",
            staged_parent.trim_end_matches('/'),
            crate::edit::leaf(&job.remote)
        );
        // FTP's interactive addition needs both the listing check and
        // a direct lookup. A case-insensitive or hidden target might be
        // absent from the listing yet already exist under this spelling.
        let activity = Notify::new();
        let commit = {
            let mut progress = reporting_activity(&activity, relay);
            let request = if matches!(target, UploadTarget::Add { ftp: true }) {
                t.rename(&stage, &destination)
            } else {
                t.commit_upload_with_progress(
                    &stage,
                    &destination,
                    previous.as_ref(),
                    &mut progress,
                )
            };
            final_reply(&destination, &activity, request).await
        };
        if let Err(error) = commit {
            tracing::warn!(cause = %describe(&error), "final upload request failed");
            if matches!(error, TransportError::Changed { .. }) {
                self.queue.lock().await.not_committed(job.id);
                Self::discard_remote_stage(t, &stage).await;
                return Err(GuardedUploadError::Refused(owlery_transport::plain(&error)));
            }
            // An explicit FTP refusal that left our private stage in place
            // can be retried. Keep the original and compare it next time.
            // A lost control connection never qualifies.
            if guard.is_none()
                && matches!(target, UploadTarget::Saved(_))
                && matches!(owlery_transport::FtpAddress::parse(&job.host), Ok(Some(_)))
                && error.reason() == owlery_transport::Reason::Refused
                && matches!(tokio::time::timeout(Duration::from_secs(10), t.size_if_present(&stage)).await,
                    Ok(Ok(Some(size))) if size == done.total)
            {
                self.queue.lock().await.not_committed(job.id);
                Self::discard_remote_stage(t, &stage).await;
                return Err(GuardedUploadError::Transport(error));
            }
            let reason = self
                .queue
                .lock()
                .await
                .get(job.id)
                .expect("committing job")
                .unconfirmed();
            // The session may be out of step. The queue retains the
            // staging name for cleanup after the user clears the job.
            return Err(GuardedUploadError::Unconfirmed(reason));
        }
        Self::discard_remote_stage(t, &stage).await;
        Ok(done)
    }

    /// Do one thing to the server that is not a transfer, and write it down.
    ///
    /// Every arm journals, including the failures: "we tried to delete this and
    /// were not allowed" is exactly what an audit log is for, and it is the
    /// only record that a delete the user asked for did not happen.
    async fn run_operation(
        &self,
        id: u64,
        job: &crate::queue::Job,
        t: &mut Box<dyn Transport>,
    ) -> Result<(), String> {
        use crate::journal::{NewEntry, Side};
        use crate::queue::Op;

        let host = job.host.clone();
        let remote = job.remote.clone();

        match &job.op {
            // Handled by the transfer path; this arm cannot be reached.
            Op::Transfer { .. } => Ok(()),

            Op::Delete => {
                if job.delete_guard.is_some() && !reviewed_parent(t.as_mut(), &remote).await {
                    return Err("The server folder changed. Refresh and review the file before deleting it.".into());
                }
                // Keep it before removing it, which for a remote file means
                // fetching it. This is the whole cost of the feature and the
                // reason a delete is a queued job with a progress bar: below
                // the ceiling the user can change their mind, and above it they
                // are told at the time rather than discovering it from a
                // missing button.
                let limit = owlery_settings::Settings::current().keep_replaced_bytes();

                // The fetch reports into the queue like any other transfer, and
                // watches the same stop flag. Without this a delete of a large
                // file was a row that sat at zero for a minute and could not be
                // paused — which is most of what queueing it was for.
                let bytes = Arc::new(AtomicU64::new(0));
                let stop = Arc::new(AtomicBool::new(false));
                // Paced like any other download, because that is what it is:
                // the file comes down the same link, and a delete that ignored
                // the cap would be the one operation able to saturate a link the
                // user had capped. It can be stopped, which is what makes
                // pacing it safe.
                let cap = Arc::new(AtomicU64::new(crate::limit::current_for(&host)));
                let scheduled_pause = Arc::new(AtomicBool::new(
                    owlery_settings::Settings::current()
                        .bandwidth_now(&job.host)
                        .paused,
                ));
                let reporter = self.spawn_reporter(
                    id,
                    Arc::clone(&bytes),
                    Arc::clone(&stop),
                    host.clone(),
                    Arc::clone(&cap),
                    Arc::clone(&scheduled_pause),
                );
                let snapshot = {
                    let lease = self.limiters.join(&host, Instant::now());
                    let mut progress = paced_progress(
                        Arc::clone(&bytes),
                        Arc::clone(&stop),
                        Arc::clone(&cap),
                        lease,
                        Arc::clone(&scheduled_pause),
                    );
                    self.keep_remote(t, &remote, limit, &mut progress).await
                };
                reporter.abort();
                let (kept, version) = snapshot?;

                // Paused or cancelled while the copy was being fetched. Nothing
                // has been deleted yet, and that is the whole reason the copy
                // comes first — stopping here costs the user nothing.
                if stop.load(Ordering::Relaxed) {
                    if let Some(snap) = kept.id() {
                        self.snapshots.forget(&snap);
                    }
                    tracing::info!(id, remote = %remote, "delete interrupted before anything was removed");
                    return Err("stopped before anything was deleted".to_owned());
                }

                if let crate::snapshot::Kept::TooBig(size) = kept {
                    tracing::info!(
                        id,
                        size,
                        remote = %remote,
                        "too large to keep — this delete cannot be undone"
                    );
                }
                let version = version.ok_or("The server file is missing or could not be verified. Refresh before trying again.")?;

                if let Some(expected) = &job.delete_guard {
                    let checked = async {
                        let snapshot_digest = kept
                            .id()
                            .and_then(|id| crate::edit::digest_of(&self.snapshots.path_of(&id)));
                        if snapshot_digest.as_ref() != Some(expected) {
                            return Err("file changed since deletion was reviewed, or a safe snapshot could not be kept".to_owned());
                        }
                        let parent = std::path::Path::new(&remote)
                            .parent()
                            .and_then(|p| p.to_str())
                            .ok_or("invalid delete path")?;
                        if t.realpath(parent).await.map_err(|e| e.to_string())? != parent {
                            return Err("delete parent changed or became a symlink".into());
                        }
                        let size = t.size_of(&remote).await.map_err(|e| e.to_string())?;
                        let current =
                            crate::commands::remote_digest(t.as_mut(), &remote, size).await?;
                        if &current != expected {
                            return Err(
                                "file changed immediately before deletion; nothing was removed"
                                    .into(),
                            );
                        }
                        if t.realpath(parent).await.map_err(|e| e.to_string())? != parent {
                            return Err(
                                "delete parent changed during verification; nothing was removed"
                                    .into(),
                            );
                        }
                        Ok(())
                    };
                    let checked = tokio::time::timeout(Duration::from_secs(60), checked)
                        .await
                        .unwrap_or_else(|_| {
                            Err("delete verification timed out; nothing was removed".into())
                        });
                    if let Err(error) = checked {
                        if let Some(id) = kept.id() {
                            self.snapshots.forget(&id);
                        }
                        return Err(error);
                    }
                }

                // The progress reporter only samples the queue and is
                // already stopped during the final checks. A pause or
                // cancellation may have arrived during any server reply.
                if let Err(reason) = self.before_request(id, kept.id()).await {
                    if let Some(snap) = kept.id() {
                        self.snapshots.forget(&snap);
                    }
                    return Err(reason);
                }

                let result = final_reply(
                    &remote,
                    &Notify::new(),
                    t.remove_if_unchanged(&remote, &version),
                )
                .await;
                if let Err(error @ TransportError::Changed { .. }) = result {
                    let mut q = self.queue.lock().await;
                    q.not_committed(id);
                    q.set_kept_earlier(id, None);
                    if let Some(snap) = kept.id() {
                        self.snapshots.forget(&snap);
                    }
                    return Err(owlery_transport::plain(&error));
                }
                let entry =
                    NewEntry::delete(Side::Remote, host, remote.clone()).bytes(version.length());
                match result {
                    Ok(()) => {
                        let saved = self
                            .journal
                            .lock()
                            .await
                            .try_record(entry.keeping(kept.id()));
                        if saved.is_err() && kept.id().is_some() {
                            return Err(HISTORY_FAILED.into());
                        }
                        tracing::info!(id, remote = %remote, "deleted");
                        Ok(())
                    }
                    Err(e) => {
                        // Two readers, two strings. The queue row and the journal get a
                        // sentence the user can act on; the log keeps the cause chain,
                        // which is the only thing a bug report can be chased with.
                        tracing::warn!(cause = %describe(&e), "transport failure");
                        // DELE/unlink may have succeeded before the connection
                        // went away. Preserve the copy even on a negative reply.
                        let reason = self
                            .queue
                            .lock()
                            .await
                            .get(id)
                            .expect("committing job")
                            .unconfirmed();
                        self.journal
                            .lock()
                            .await
                            .record(entry.keeping(kept.id()).outcome(
                                crate::journal::Outcome::Unconfirmed {
                                    reason: reason.clone(),
                                },
                            ));
                        Err(reason)
                    }
                }
            }

            Op::RemoveDir { side } => {
                self.before_request(id, None).await?;
                // Local as well as remote, because a move removes its source
                // directories and those may be on this machine — see the op's
                // own note for why that one case cannot be done inline.
                let (path, result) = match side {
                    Side::Local => {
                        let path = job.local.to_string_lossy().into_owned();
                        let r = tokio::fs::remove_dir(&job.local)
                            .await
                            .map_err(|e| format!("could not remove {path}: {e}"));
                        (path, r)
                    }
                    Side::Remote => (
                        remote.clone(),
                        final_reply(&remote, &Notify::new(), t.remove_dir(&remote))
                            .await
                            .map_err(|e| {
                                tracing::warn!(cause = %describe(&e), "transport failure");
                                owlery_transport::plain(&e)
                            }),
                    ),
                };
                let entry = NewEntry::remove_folder(*side, host, path.clone());
                match result {
                    Ok(()) => {
                        self.journal.lock().await.record(entry);
                        tracing::info!(id, %path, "removed the directory");
                        Ok(())
                    }
                    Err(reason) => {
                        self.journal
                            .lock()
                            .await
                            .record(entry.failed(reason.clone()));
                        Err(reason)
                    }
                }
            }

            Op::Rename { to } => {
                self.before_request(id, None).await?;
                let bytes = Arc::new(AtomicU64::new(0));
                let stop = Arc::new(AtomicBool::new(false));
                let cap = Arc::new(AtomicU64::new(crate::limit::current_for(&host)));
                let paused = Arc::new(AtomicBool::new(
                    owlery_settings::Settings::current()
                        .bandwidth_now(&host)
                        .paused,
                ));
                let reporter = self.spawn_reporter(
                    id,
                    Arc::clone(&bytes),
                    Arc::clone(&stop),
                    host.clone(),
                    Arc::clone(&cap),
                    Arc::clone(&paused),
                );
                let lease = self.limiters.join(&host, Instant::now());
                let mut progress = paced_progress(bytes, stop, cap, lease, paused);
                let activity = Notify::new();
                let result = final_reply(
                    &remote,
                    &activity,
                    t.rename_with_progress(
                        &remote,
                        to,
                        &mut reporting_activity(&activity, &mut progress),
                    ),
                )
                .await;
                reporter.abort();
                let entry = NewEntry::rename(Side::Remote, host, remote.clone(), to.clone());
                match result {
                    Ok(()) => {
                        self.journal.lock().await.record(entry);
                        tracing::info!(id, from = %remote, to = %to, "renamed");
                        Ok(())
                    }
                    Err(e) => {
                        // Two readers, two strings. The queue row and the journal get a
                        // sentence the user can act on; the log keeps the cause chain,
                        // which is the only thing a bug report can be chased with.
                        tracing::warn!(cause = %describe(&e), "transport failure");
                        let reason = if matches!(e, TransportError::Rename { .. }) {
                            format!("Owlery could not confirm the rename. Check both {remote} and {to} before trying again.")
                        } else {
                            owlery_transport::plain(&e)
                        };
                        self.journal
                            .lock()
                            .await
                            .record(entry.failed(reason.clone()));
                        Err(reason)
                    }
                }
            }

            Op::MakeDir => {
                // A reviewed absolute destination must not follow an ancestor
                // that was replaced by a link while the job waited in the queue.
                let parent = remote
                    .rsplit_once('/')
                    .map(|(p, _)| if p.is_empty() { "/" } else { p })
                    .filter(|_| remote.starts_with('/'))
                    .ok_or_else(|| {
                        "Use an absolute server path when creating a folder.".to_owned()
                    })?;
                let resolved = t
                    .realpath(parent)
                    .await
                    .map_err(|e| owlery_transport::plain(&e))?;
                if resolved.trim_end_matches('/') != parent.trim_end_matches('/') {
                    return Err("The destination parent changed or crosses a symbolic link; no folder was created.".into());
                }
                self.before_request(id, None).await?;
                let result = final_reply(&remote, &Notify::new(), t.create_dir(&remote)).await;
                let entry = NewEntry::new_folder(Side::Remote, host, remote.clone());
                match result {
                    Ok(()) => {
                        self.journal.lock().await.record(entry);
                        tracing::info!(id, remote = %remote, "created the directory");
                        Ok(())
                    }
                    Err(e) => {
                        // Two readers, two strings. The queue row and the journal get a
                        // sentence the user can act on; the log keeps the cause chain,
                        // which is the only thing a bug report can be chased with.
                        tracing::warn!(cause = %describe(&e), "transport failure");
                        let reason = owlery_transport::plain(&e);
                        self.journal
                            .lock()
                            .await
                            .record(entry.failed(reason.clone()));
                        Err(reason)
                    }
                }
            }
        }
    }

    /// A completed copy is not permission to remove a file saved over
    /// its source during the transfer. Failure here leaves both versions.
    async fn remove_source(
        &self,
        job: &crate::queue::Job,
        t: &mut Box<dyn Transport>,
        local_before: Option<LocalVersion>,
        length: u64,
        progress: &mut Progress<'_>,
    ) -> Result<(), String> {
        let stopped = "the move stopped before removing the source. Check both folders.";
        if !self.queue.lock().await.is_running(job.id) {
            return Err(stopped.into());
        }
        let uploading = job.op.direction() == Some(Direction::Upload);
        if uploading && !LocalVersion::read(&job.local).is_ok_and(|now| now == local_before) {
            return Err(
                "the original changed. Compare both folders before removing anything.".into(),
            );
        }
        // In either direction the committed copy has to match the
        // original. A length check cannot detect a stale resumed prefix.
        // The durable intent covers both halves of the move.
        let activity = Notify::new();
        let (version, remote) = while_active(
            &activity,
            crate::transfer_check::verify_remote(
                t.as_mut(),
                &job.remote,
                &job.local,
                length,
                &mut reporting_activity(&activity, progress),
            ),
        )
        .await
        .ok_or("The server stopped answering during verification. The source was not removed.")??;
        if uploading {
            return crate::limit::blocking(|| {
                crate::transfer_check::remove_local(&job.local, local_before)
            });
        }
        if job.move_source != Some(MoveSource::Remote(remote.fingerprint())) {
            return Err(
                "The original changed. Compare both versions before removing anything.".into(),
            );
        }
        crate::limit::blocking(|| crate::transfer_check::confirm_download(&job.local, version))?;
        final_reply(
            &job.remote,
            &Notify::new(),
            t.remove_if_unchanged(&job.remote, &remote),
        )
        .await
        .map_err(|e| {
            tracing::warn!(cause = %describe(&e), "transport failure");
            format!(
                "Could not confirm removal of the server file. {}",
                owlery_transport::plain(&e)
            )
        })
    }

    /// Write a finished move into the journal.
    ///
    /// One line, not a transfer plus a delete. Two lines would read as "a copy
    /// was made, and separately something was deleted", which is a different
    /// account of what happened to someone's file — and it would offer two
    /// undos, one of which puts the file in both places.
    async fn record_move(
        &self,
        job: &crate::queue::Job,
        bytes: u64,
        replaced: Option<String>,
    ) -> bool {
        let local = job.local.to_string_lossy().into_owned();
        let (side, path, from) = match job.op.direction() {
            Some(Direction::Upload) => (crate::journal::Side::Remote, job.remote.clone(), local),
            _ => (crate::journal::Side::Local, local, job.remote.clone()),
        };
        let entry = crate::journal::NewEntry::moved(side, job.host.clone(), from, path)
            .bytes(bytes)
            .keeping(replaced);
        self.journal.lock().await.try_record(entry).is_ok()
    }

    async fn wait_job_stopped(&self, id: u64) {
        loop {
            if !self
                .queue
                .lock()
                .await
                .get(id)
                .is_some_and(|job| job.state == JobState::Running)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Open a session to `host`, whichever arm it names.
    ///
    /// The SSH arm spawns `ssh`, which asks for anything it needs through
    /// `owlery-askpass`. The FTP arm has no hook of its own, so the password is
    /// fetched here first — from the cache, the keyring or the vault when it is
    /// remembered, otherwise by putting the question on screen and waiting —
    /// and handed to the transport. Failures come back as the text to fail the
    /// job with.
    async fn open_transport(&self, host: &str, job_id: u64) -> Result<Box<dyn Transport>, String> {
        let target = Target {
            host: host.to_owned(),
            config_file: self.ssh_config.clone(),
        };
        let destination = target.destination().map_err(|e| e.to_string())?;
        let opened = match destination {
            owlery_transport::Destination::Ssh(target) => {
                SystemSsh::connect_for_job(target, job_id)
                    .await
                    .map(|t| Box::new(t) as Box<dyn Transport>)
            }
            owlery_transport::Destination::Ftp(address) => {
                let tag = address.render();
                let Some(password) = self.password_for(&tag, &address.prompt()).await else {
                    return Err("nobody answered the password prompt".to_owned());
                };
                owlery_transport::Ftp::connect(&address.target(&password))
                    .await
                    .map(|t| Box::new(t) as Box<dyn Transport>)
            }
            owlery_transport::Destination::S3(address) => {
                let password = self
                    .password_for(&address.render(), &address.prompt())
                    .await
                    .ok_or_else(|| "nobody answered the credential prompt".to_owned())?;
                owlery_transport::S3::connect(&address, &password)
                    .await
                    .map(|t| Box::new(t) as Box<dyn Transport>)
            }
            owlery_transport::Destination::WebDav(address) => {
                let password = self
                    .password_for(&address.render(), &address.prompt())
                    .await
                    .ok_or_else(|| "nobody answered the credential prompt".to_owned())?;
                if address.endpoint.starts_with("http:") {
                    owlery_transport::WebDav::connect_plaintext(
                        &address,
                        &password,
                        owlery_transport::PlaintextWarning::for_host(&address.endpoint),
                    )
                    .await
                    .map(|t| Box::new(t) as Box<dyn Transport>)
                } else {
                    owlery_transport::WebDav::connect(&address, &password)
                        .await
                        .map(|t| Box::new(t) as Box<dyn Transport>)
                }
            }
        };
        opened.map_err(|e| describe(&e))
    }

    /// A password for `tag`, asking the human if nothing remembers it.
    ///
    /// The same four answers `Secrets::ask` gives `owlery-askpass`, handled the
    /// way `SecretService::ask` handles them — except that the question goes
    /// out through the engine's own emitter, because no D-Bus caller is on the
    /// line to carry it.
    async fn password_for(&self, tag: &str, prompt: &str) -> Option<String> {
        use crate::secrets::Ask;
        match self.secrets.ask(tag, prompt).await {
            Ask::Cached(secret) => Some(secret),
            Ask::Joined { id, waiter } => self.secrets.wait(id, waiter).await,
            Ask::Ask { id, waiter } => {
                self.put_on_screen(id, tag, prompt).await?;
                self.secrets.wait(id, waiter).await
            }
            Ask::Unlock { question, waiter } => {
                self.put_on_screen(question.id, &question.tag, &question.prompt)
                    .await?;
                self.secrets.wait(question.id, waiter).await
            }
        }
    }

    async fn put_on_screen(&self, id: u64, tag: &str, prompt: &str) -> Option<()> {
        let Some(emitter) = &self.emitter else {
            tracing::warn!(
                tag,
                "a password is needed and there is no way to ask for it"
            );
            return None;
        };
        match crate::service::SecretService::secret_needed(emitter, id, tag, prompt).await {
            Ok(()) => {
                tracing::info!(id, tag, "asking for a password for an FTP session");
                Some(())
            }
            Err(e) => {
                tracing::warn!(tag, "could not put the password question on screen: {e}");
                None
            }
        }
    }

    async fn refuse(&self, id: u64, reason: String) {
        let mut q = self.queue.lock().await;
        if q.is_running(id) {
            q.give_up(id, reason);
            self.checkpoint(&q);
        }
        self.wake.notify_waiters();
    }

    async fn fail(&self, id: u64, reason: &str) {
        let mut q = self.queue.lock().await;
        // A server can answer well after Pause or Cancel. Check under the
        // same lock that would give this job a failure and another attempt.
        if !q.is_running(id) {
            self.wake.notify_waiters();
            return;
        }
        // Counted on the job, so it survives the requeue that a retry performs.
        // Keeping it inside the Failed state lost it on every retry, which meant
        // attempts never passed 1 and a dead host was retried for ever.
        let attempts = q.bump_attempts(id);
        q.set_state(
            id,
            JobState::Failed {
                reason: reason.to_owned(),
            },
        );
        self.checkpoint(&q);
        // Asked of the job rather than recomputed from the count, so what the
        // engine does next and what the window is told are the same decision.
        if q.get(id).is_some_and(crate::queue::Job::will_be_retried) {
            let wait = backoff(attempts);
            if let Ok(mut m) = self.retry_at.lock() {
                m.insert(id, Instant::now() + wait);
            }
            tracing::warn!(id, attempts, ?wait, "failed, will retry: {reason}");
        } else {
            tracing::error!(id, attempts, "giving up: {reason}");
        }
        self.wake.notify_waiters();
    }

    /// Copies the progress atomic into the queue on a timer, refreshes the
    /// speed limit, and tells the transfer to stop if the job was paused or
    /// cancelled underneath it.
    fn spawn_reporter(
        &self,
        id: u64,
        bytes: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
        host: String,
        cap: Arc<AtomicU64>,
        scheduled_pause: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        let queue = Arc::clone(&self.queue);
        let path = self.path.clone();
        let announce = Arc::clone(&self.announce);
        // One meter per *run*, living entirely inside this task. That is what
        // makes a retry or a resume start measuring afresh without anything
        // having to notice that it is one: the previous run's samples went with
        // the previous run's reporter.
        let mut meter = crate::rate::Meter::new();
        let mut ticks: u32 = 0;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(PROGRESS_INTERVAL).await;
                // Re-read the speed limit here, on the timer that is already
                // ticking, rather than starting a second one: a limit turned
                // down is meant to be about the transfer being watched, and a
                // quarter of a second is as immediate as anyone can tell. Read
                // before the queue lock is taken, because it touches the disk
                // and nothing else in the daemon should wait behind that.
                let bandwidth = owlery_settings::Settings::current().bandwidth_now(&host);
                cap.store(
                    bandwidth.limit.map_or(0, NonZeroU64::get),
                    Ordering::Relaxed,
                );
                scheduled_pause.store(bandwidth.paused, Ordering::Relaxed);
                let mut q = queue.lock().await;
                let done = bytes.load(Ordering::Relaxed);
                // A fast Pause/Resume can leave this Queued before the old
                // worker sees Paused. It must still stop and release the part.
                if !q.is_running(id) {
                    stop.store(true, Ordering::Relaxed);
                    return;
                }
                // Sampled on the timer rather than from the transfer's progress
                // callback, and that is the whole reason a stall reads as zero:
                // a transfer that has stopped feeding bytes still gets sampled,
                // with the same count, until the window holds nothing but
                // standing still.
                meter.observe(Instant::now(), done);
                q.set_progress(id, done, None);
                q.set_rate(id, meter.rate());
                // Progress is a display value — the `.filepart` on disk is what
                // a resume reads — so it is written down now and then, not on
                // every tick. Saving here four times a second rewrote and synced
                // the whole queue per running transfer, under the lock every
                // worker and every bus call waits on (2026-12-09).
                ticks += 1;
                if ticks.is_multiple_of(SAVE_PROGRESS_EVERY) {
                    if let Err(e) = q.save(&path) {
                        tracing::warn!("could not save transfer progress: {e}");
                    }
                }
                // Progress is the one announcement that is not a state change.
                // At PROGRESS_INTERVAL it is four a second during a transfer,
                // which is the cadence a progress bar needs and nowhere near
                // the per-byte signal the interface docs rule out.
                announce.notify_one();
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn slow_verification_can_take_minutes_but_an_idle_server_times_out() {
        let activity = Notify::new();
        let slow = async {
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_secs(20)).await;
                activity.notify_one();
            }
            true
        };
        assert_eq!(while_active(&activity, slow).await, Some(true));
        let idle = Notify::new();
        assert_eq!(
            while_active(&idle, std::future::pending::<()>()).await,
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_final_request_times_out_even_if_the_connection_stays_open() {
        let start = tokio::time::Instant::now();
        let idle = Notify::new();
        let error = final_reply("/notes", &idle, std::future::pending())
            .await
            .unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        assert!(matches!(error, TransportError::Transfer { source, .. }
            if source.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)));
    }

    #[test]
    fn backoff_grows_then_stops_growing() {
        assert_eq!(backoff(1), Duration::from_secs(2));
        assert_eq!(backoff(2), Duration::from_secs(4));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(4), Duration::from_secs(16));
        // Capped, so a long-dead host does not push the next try over the horizon.
        assert_eq!(backoff(9), Duration::from_secs(16));
    }
}
