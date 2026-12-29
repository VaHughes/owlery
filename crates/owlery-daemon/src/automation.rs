// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved, daemon-owned additive syncs. A timer and a local-tree watcher feed the
//! same complete walk and reviewed planner used by the interactive sync dialog.
//! One run and one queued operation at a time deliberately bound both resource
//! use and the amount of work a pause must stop. Finished automation queue rows
//! are retired; the journal remains the durable per-file history.

use std::collections::{BTreeMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owlery_transport::Transport;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::engine::Deps;
use crate::queue::{Direction, JobState, Op};
use crate::remote_access::Access;
use crate::sync_plan::{self, Act, Found, Mode, Reason, Step, Way, Why};

/// No SHA-256 digest has this spelling. A transfer created from an absent
/// destination must still find it absent when the engine begins writing.
pub const EXPECT_ABSENT: &str = "owlery:destination-must-be-absent";
const MAX_JOBS: usize = 64;
const MAX_ENTRIES: usize = 20_000;
const MAX_CHECK_BYTES: u64 = 64 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Trigger {
    Interval { seconds: u64 },
    Watch { debounce_seconds: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub name: String,
    pub host: String,
    pub local_root: String,
    pub remote_root: String,
    pub direction: Direction,
    pub trigger: Trigger,
    #[serde(default)]
    pub excludes: Vec<String>,
    #[serde(default)]
    pub allow_overwrite: bool,
}

impl Spec {
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() || self.name.len() > 120 {
            return Err("Give this sync a name of at most 120 bytes".into());
        }
        if self.host.trim().is_empty() || self.host.len() > 4096 {
            return Err("A server is required".into());
        }
        if owlery_transport::FtpAddress::parse(&self.host)
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Err("Scheduled and watched sync currently requires SFTP; use interactive sync for FTP/FTPS".into());
        }
        for root in [&self.local_root, &self.remote_root] {
            if !root.starts_with('/')
                || root.contains('\0')
                || root.split('/').any(|s| s == ".." || s == ".")
            {
                return Err(
                    "Both folders must be absolute paths without . or .. components".into(),
                );
            }
        }
        if self.excludes.len() > 128 || self.excludes.iter().any(|p| p.len() > 1024) {
            return Err("Use at most 128 exclusions, each at most 1024 bytes".into());
        }
        match self.trigger {
            Trigger::Interval { seconds } if !(60..=31_536_000).contains(&seconds) => {
                Err("The interval must be between one minute and one year".into())
            }
            Trigger::Watch { debounce_seconds } if !(2..=3600).contains(&debounce_seconds) => {
                Err("The quiet period must be between 2 seconds and one hour".into())
            }
            Trigger::Watch { .. } if self.direction != Direction::Upload => {
                Err("Watching a local folder syncs to the server".into())
            }
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct View {
    pub id: u64,
    pub spec: Spec,
    pub enabled: bool,
    pub status: String,
    pub last_run: Option<u64>,
    pub next_run: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RootIdentity {
    device: u64,
    inode: u64,
}

impl RootIdentity {
    fn read(root: &Path) -> Result<Self, String> {
        let meta = std::fs::symlink_metadata(root)
            .map_err(|e| format!("The local folder is unavailable: {e}"))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err("The local root must be a real folder, not a symbolic link".into());
        }
        // An ancestor link can redirect a root just as readily as a link at
        // the leaf. Store/use its canonical spelling only when it is literal.
        let canonical = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
        if canonical != root {
            return Err("Use the local folder's real path, without symbolic links".into());
        }
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Saved {
    view: View,
    root: RootIdentity,
    /// Ownership is persisted before publishing a child queue job. A daemon
    /// restart waits for that exact job instead of enqueueing another copy.
    active_job: Option<u64>,
    #[serde(default)]
    baselines: BTreeMap<String, String>,
    #[serde(default)]
    staging: Option<PathBuf>,
    #[serde(default)]
    pending_baseline: Option<(String, String)>,
    #[serde(skip)]
    generation: u64,
    #[serde(skip)]
    requested: bool,
    #[serde(skip)]
    watch: Watch,
}

#[derive(Debug, Clone, Default)]
struct Watch {
    observed: Option<String>,
    synced: Option<String>,
    changed_at: u64,
    /// The kernel's word on whether anything under the root has changed.
    /// `None` until the first walk, and for good if watches cannot be added
    /// (too many folders for the user's inotify limit): then every tick walks,
    /// as every tick did before this existed.
    notifier: Option<Arc<Notifier>>,
    /// When the tree was last walked, in milliseconds.
    walked_at: u64,
}

/// A full walk at least this often even when inotify says nothing changed,
/// for the changes it cannot see (a network filesystem changed from another
/// machine).
const RECHECK_MS: u64 = 30_000;

/// An inotify descriptor watching every folder of one sync's local tree.
///
/// The watcher used to walk the whole tree — an `lstat` per entry, up to
/// twenty thousand — every second, for every watched sync, for ever
/// (2026-12-09). Now a tick asks the kernel first and walks only when
/// something changed.
#[derive(Debug)]
struct Notifier {
    fd: rustix::fd::OwnedFd,
}

impl Notifier {
    fn new() -> Option<Self> {
        use rustix::fs::inotify::{init, CreateFlags};
        init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)
            .ok()
            .map(|fd| Self { fd })
    }

    /// Watch `root` and every folder found under it. Adding a folder already
    /// watched is harmless, so this is called after every walk; one created
    /// since is caught by its parent's event and added on the walk that
    /// event causes. False when the user's limit on watches is reached.
    fn watch(&self, root: &Path, found: &[Found]) -> bool {
        use rustix::fs::inotify::{add_watch, WatchFlags};
        let flags = WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MODIFY
            | WatchFlags::ATTRIB
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::MOVED_FROM
            | WatchFlags::MOVED_TO
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF
            | WatchFlags::DONT_FOLLOW;
        std::iter::once(root.to_path_buf())
            .chain(found.iter().filter(|f| f.is_dir).map(|f| root.join(&f.rel)))
            .all(|dir| match add_watch(&self.fd, &dir, flags) {
                Ok(_) => true,
                // Gone between the walk and now: its parent's event will say.
                Err(e) => e == rustix::io::Errno::NOENT,
            })
    }

    /// Whether nothing has happened since the last call. Reading the events
    /// is what clears them; their contents do not matter, only that there
    /// were some (a queue overflow is an event too).
    fn quiet(&self) -> bool {
        let mut buf = [0u8; 4096];
        let mut quiet = true;
        loop {
            match rustix::io::read(&self.fd, &mut buf) {
                Ok(0) | Err(_) => return quiet,
                Ok(_) => quiet = false,
            }
        }
    }
}

impl Watch {
    fn observe(&mut self, digest: String, now: u64, debounce: u64) -> bool {
        if self.observed.as_ref() != Some(&digest) {
            self.observed = Some(digest.clone());
            self.changed_at = now;
        }
        self.synced.as_ref() != Some(&digest) && now.saturating_sub(self.changed_at) >= debounce
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    next_id: u64,
    jobs: BTreeMap<u64, Saved>,
}

struct Inner {
    state: Mutex<State>,
    path: PathBuf,
    deps: Deps,
    access: Access,
    wake: tokio::sync::Notify,
}

#[derive(Clone)]
pub struct Automation(Arc<Inner>);

/// Read the saved syncs, keeping every entry that can be read.
///
/// Whatever cannot be — a file that is not JSON, an entry from a newer
/// version, more than [`MAX_JOBS`] — is left out, and the file as it was is
/// copied beside it first (`automations.json.unreadable`) so nothing is lost
/// when the next save rewrites it. Any of those used to stop the daemon from
/// starting, and with it every transfer (2026-12-09).
fn load_state(path: &Path, bytes: &[u8]) -> State {
    #[derive(Deserialize)]
    struct Loose {
        #[serde(default)]
        next_id: u64,
        #[serde(default)]
        jobs: BTreeMap<u64, serde_json::Value>,
    }
    let set_aside = |why: &str| {
        let aside = path.with_extension("json.unreadable");
        tracing::warn!(
            "saved syncs: {why}; the file as it was is kept at {}",
            aside.display()
        );
        if let Err(e) = std::fs::write(&aside, bytes) {
            tracing::error!("could not keep a copy of the saved syncs: {e}");
        }
    };
    let loose: Loose = match serde_json::from_slice(bytes) {
        Ok(loose) => loose,
        Err(e) => {
            set_aside(&format!(
                "could not read the file ({e}), so none were loaded"
            ));
            return State::default();
        }
    };
    let mut state = State {
        next_id: loose.next_id,
        jobs: BTreeMap::new(),
    };
    let mut lost = Vec::new();
    for (id, value) in loose.jobs {
        if state.jobs.len() >= MAX_JOBS {
            lost.push(format!("{id} (over the limit of {MAX_JOBS})"));
            continue;
        }
        match serde_json::from_value::<Saved>(value) {
            Ok(saved) => {
                state.next_id = state.next_id.max(id + 1);
                state.jobs.insert(id, saved);
            }
            Err(e) => lost.push(format!("{id} ({e})")),
        }
    }
    if !lost.is_empty() {
        set_aside(&format!("left out {}", lost.join(", ")));
    }
    state
}

impl Automation {
    pub fn open(path: PathBuf, deps: Deps) -> Result<Self, String> {
        let mut state = match std::fs::read(&path) {
            Ok(bytes) => load_state(&path, &bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(format!("Could not open saved syncs: {e}")),
        };
        for saved in state.jobs.values_mut() {
            // Saved before a rule tightened, or edited by hand: kept, and
            // turned off with the reason, rather than stopping the daemon —
            // which is what one such entry used to do (2026-12-09).
            if let Err(reason) = saved.view.spec.validate() {
                tracing::warn!(id = saved.view.id, "turned off a saved sync: {reason}");
                saved.view.enabled = false;
                saved.view.status = format!("Turned off: {reason}");
                continue;
            }
            if saved.active_job.is_some() {
                saved.view.status = "Resuming the operation that survived shutdown".into();
            }
        }
        // A job id this file names must never be handed out again. The
        // automation state is saved before the queue (ownership first, see
        // `child`), so a daemon that died between the two writes left a queue
        // whose next id was the very one recorded here. The next job queued
        // (another sync's, or the user's) got it, and recovery adopted that job
        // as this sync's: cancelling it if paused, or recording a baseline for
        // bytes that were never sent if done. Nothing else holds the queue
        // while the daemon is starting, so `try_lock` cannot miss.
        if let Some(highest) = state.jobs.values().filter_map(|s| s.active_job).max() {
            match deps.queue.try_lock() {
                Ok(mut queue) => queue.reserve_through(highest),
                Err(_) => tracing::warn!("could not reserve the ids saved syncs refer to"),
            }
        }
        let access = Access {
            ssh_config: deps.ssh_config.clone(),
            secrets: deps.secrets.clone(),
            emitter: deps.emitter.clone(),
        };
        Ok(Self(Arc::new(Inner {
            state: Mutex::new(state),
            path,
            deps,
            access,
            wake: tokio::sync::Notify::new(),
        })))
    }

    pub async fn list(&self) -> Vec<View> {
        self.0
            .state
            .lock()
            .await
            .jobs
            .values()
            .map(|s| s.view.clone())
            .collect()
    }

    pub async fn add(&self, spec: Spec) -> Result<u64, String> {
        spec.validate()?;
        let root = RootIdentity::read(Path::new(&spec.local_root))?;
        let mut state = self.0.state.lock().await;
        if state.jobs.len() >= MAX_JOBS {
            return Err("At most 64 syncs can be saved".into());
        }
        let previous = state.clone();
        let id = state
            .next_id
            .checked_add(1)
            .ok_or("No more sync identifiers are available")?;
        state.next_id = id;
        state.jobs.insert(
            id,
            Saved {
                view: View {
                    id,
                    spec,
                    enabled: true,
                    status: "Waiting for the first sync".into(),
                    last_run: None,
                    next_run: Some(now()),
                },
                root,
                active_job: None,
                baselines: BTreeMap::new(),
                staging: None,
                pending_baseline: None,
                generation: 0,
                requested: false,
                watch: Watch::default(),
            },
        );
        self.persist_or_restore(&mut state, previous)?;
        self.0.wake.notify_one();
        Ok(id)
    }

    pub async fn set_enabled(&self, id: u64, enabled: bool) -> Result<(), String> {
        let mut state = self.0.state.lock().await;
        let previous = state.clone();
        let saved = state
            .jobs
            .get_mut(&id)
            .ok_or("That sync no longer exists")?;
        // One turned off at startup for breaking a rule still breaks it.
        if enabled {
            saved.view.spec.validate()?;
        }
        saved.view.enabled = enabled;
        saved.generation = saved.generation.wrapping_add(1);
        saved.requested = false;
        saved.view.status = if enabled {
            "Waiting for the next sync"
        } else {
            "Paused"
        }
        .into();
        saved.view.next_run = enabled.then(now);
        saved.watch = Watch::default();
        let active = saved.active_job;
        let staging = if !enabled {
            saved.pending_baseline = None;
            saved.staging.take()
        } else {
            None
        };
        self.persist_or_restore(&mut state, previous)?;
        if !enabled {
            self.cancel_child(active).await?;
            if let Some(path) = staging {
                let _ = std::fs::remove_file(path);
            }
        }
        self.0.wake.notify_one();
        Ok(())
    }

    pub async fn run_now(&self, id: u64) -> Result<(), String> {
        let mut state = self.0.state.lock().await;
        let previous = state.clone();
        let saved = state
            .jobs
            .get_mut(&id)
            .ok_or("That sync no longer exists")?;
        if !saved.view.enabled {
            return Err("Resume this sync before running it".into());
        }
        // A bool coalesces repeated clicks and changes while a run is active.
        saved.requested = true;
        saved.view.next_run = Some(now());
        self.persist_or_restore(&mut state, previous)?;
        self.0.wake.notify_one();
        Ok(())
    }

    pub async fn remove(&self, id: u64) -> Result<(), String> {
        let mut state = self.0.state.lock().await;
        let previous = state.clone();
        let saved = state.jobs.remove(&id).ok_or("That sync no longer exists")?;
        self.persist_or_restore(&mut state, previous)?;
        self.cancel_child(saved.active_job).await?;
        if let Some(path) = saved.staging {
            let _ = std::fs::remove_file(path);
        }
        self.0.wake.notify_one();
        Ok(())
    }

    fn persist_or_restore(&self, state: &mut State, previous: State) -> Result<(), String> {
        if let Err(e) = save(&self.0.path, state) {
            *state = previous;
            return Err(e);
        }
        Ok(())
    }

    async fn cancel_child(&self, id: Option<u64>) -> Result<(), String> {
        if let Some(id) = id {
            let mut queue = self.0.deps.queue.lock().await;
            queue.remove(id);
            queue.save(&self.0.deps.path).map_err(|e| e.to_string())?;
            self.0.deps.announce.notify_one();
            self.0.deps.wake.notify_waiters();
        }
        Ok(())
    }

    // Startup garbage collection is deferred until run(), after main has
    // acquired the single-instance bus name. Merely opening a second daemon
    // must never remove a private file the first daemon is about to queue.
    async fn clean_staging(&self) {
        let mut state = self.0.state.lock().await;
        let staging_root = self.0.path.with_extension("files");
        for saved in state
            .jobs
            .values_mut()
            .filter(|saved| saved.active_job.is_none())
        {
            if let Some(staged) = saved.staging.take() {
                let _ = std::fs::remove_file(staged);
            }
            saved.pending_baseline = None;
        }
        let referenced: HashSet<_> = state
            .jobs
            .values()
            .filter_map(|saved| saved.staging.as_ref())
            .collect();
        if let Ok(entries) = std::fs::read_dir(&staging_root) {
            for entry in entries.flatten() {
                if !referenced.contains(&entry.path())
                    && entry.file_type().is_ok_and(|kind| kind.is_file())
                {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        if let Err(e) = save(&self.0.path, &state) {
            tracing::error!("{e}");
        }
    }

    /// One global worker prevents overlapping walks or growing a backlog when
    /// a server is slow. A missed timer becomes one due run, never N catch-ups.
    pub async fn run(self) {
        self.clean_staging().await;
        loop {
            let jobs: Vec<Saved> = self.0.state.lock().await.jobs.values().cloned().collect();
            for saved in jobs {
                if let Some(child) = saved.active_job {
                    if saved.view.enabled {
                        let result = self
                            .wait_child(saved.view.id, saved.generation, child)
                            .await;
                        self.finish(&saved, result.map(|()| "Recovered the operation from the last session; a fresh scan follows".into()), false).await;
                    } else {
                        let _ = self.cancel_child(Some(child)).await;
                        self.clear_child(saved.view.id, child, false).await;
                    }
                    continue;
                }
                if !saved.view.enabled {
                    continue;
                }
                match self.due(&saved).await {
                    Ok(true) => {
                        let Some(run) = self.begin_run(saved.view.id, saved.generation).await
                        else {
                            continue;
                        };
                        let result = self.execute(&run).await;
                        self.finish(&run, result, true).await;
                    }
                    Ok(false) => {}
                    Err(e) => self.finish(&saved, Err(e), false).await,
                }
            }
            tokio::select! {
                () = self.0.wake.notified() => {},
                () = tokio::time::sleep(Duration::from_secs(1)) => {},
            }
        }
    }

    async fn due(&self, saved: &Saved) -> Result<bool, String> {
        if saved.requested {
            return Ok(true);
        }
        let time = now();
        match saved.view.spec.trigger {
            Trigger::Interval { .. } => Ok(saved.view.next_run.is_none_or(|at| at <= time)),
            Trigger::Watch { debounce_seconds } => {
                if saved.view.next_run.is_some_and(|at| at > time) {
                    return Ok(false);
                }
                let millis = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX);
                let watch = &saved.watch;
                let unchanged = watch.observed.is_some()
                    && millis.saturating_sub(watch.walked_at) < RECHECK_MS
                    && watch.notifier.as_ref().is_some_and(|n| n.quiet());
                let (fingerprint, notifier) = if unchanged {
                    (watch.observed.clone().unwrap_or_default(), None)
                } else {
                    let spec = saved.view.spec.clone();
                    let root = saved.root.clone();
                    let notifier = watch.notifier.clone();
                    let first = watch.walked_at == 0;
                    tokio::task::spawn_blocking(move || {
                        let (found, fingerprint) = local_walk(&spec, &root)?;
                        let notifier = notifier
                            .or_else(|| first.then(Notifier::new).flatten().map(Arc::new))
                            .filter(|n| n.watch(Path::new(&spec.local_root), &found));
                        Ok::<_, String>((fingerprint, Some(notifier)))
                    })
                    .await
                    .map_err(|e| e.to_string())??
                };
                let mut state = self.0.state.lock().await;
                let Some(live) = state.jobs.get_mut(&saved.view.id) else {
                    return Ok(false);
                };
                if !live.view.enabled || live.generation != saved.generation {
                    return Ok(false);
                }
                if let Some(notifier) = notifier {
                    live.watch.notifier = notifier;
                    live.watch.walked_at = millis;
                }
                Ok(live
                    .watch
                    .observe(fingerprint, millis, debounce_seconds.saturating_mul(1000)))
            }
        }
    }

    async fn begin_run(&self, id: u64, generation: u64) -> Option<Saved> {
        let mut state = self.0.state.lock().await;
        let saved = state.jobs.get_mut(&id)?;
        if !saved.view.enabled || saved.generation != generation {
            return None;
        }
        saved.requested = false;
        saved.view.status = "Checking both folders".into();
        let run = saved.clone();
        if let Err(e) = save(&self.0.path, &state) {
            tracing::error!("{e}");
            return None;
        }
        Some(run)
    }

    async fn finish(&self, run: &Saved, result: Result<String, String>, attempted: bool) {
        let mut state = self.0.state.lock().await;
        let Some(saved) = state.jobs.get_mut(&run.view.id) else {
            return;
        };
        if saved.generation != run.generation {
            return;
        }
        let time = now();
        let succeeded = result.is_ok();
        saved.view.status = match result {
            Ok(message) => message,
            Err(error) => format!("Stopped: {error}"),
        };
        saved.active_job = None;
        if let Some(path) = saved.staging.take() {
            let _ = std::fs::remove_file(path);
        }
        saved.pending_baseline = None;
        if attempted {
            saved.view.last_run = Some(time);
        }
        let delay = match saved.view.spec.trigger {
            Trigger::Interval { seconds } => seconds,
            Trigger::Watch { .. } if !succeeded => 60,
            Trigger::Watch { .. } => 0,
        };
        saved.view.next_run = saved.view.enabled.then_some(time.saturating_add(delay));
        if succeeded && attempted {
            saved.watch.synced = run.watch.observed.clone();
        }
        if let Err(e) = save(&self.0.path, &state) {
            tracing::error!("{e}");
        }
    }

    async fn ensure_running(&self, run: &Saved) -> Result<(), String> {
        let state = self.0.state.lock().await;
        match state.jobs.get(&run.view.id) {
            Some(saved) if saved.view.enabled && saved.generation == run.generation => Ok(()),
            _ => Err("This sync was paused or removed".into()),
        }
    }

    async fn execute(&self, run: &Saved) -> Result<String, String> {
        self.ensure_running(run).await?;
        let spec = run.view.spec.clone();
        let root = run.root.clone();
        let (local, _) = tokio::task::spawn_blocking(move || local_walk(&spec, &root))
            .await
            .map_err(|e| e.to_string())??;
        let mut remote = tokio::time::timeout(IO_TIMEOUT, self.0.access.open(&run.view.spec.host))
            .await
            .map_err(|_| "Connecting to the server timed out")??;
        let result = self.execute_connected(run, &local, remote.as_mut()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), remote.close()).await;
        result
    }

    async fn execute_connected(
        &self,
        run: &Saved,
        local: &[Found],
        remote: &mut dyn Transport,
    ) -> Result<String, String> {
        let spec = &run.view.spec;
        let other = tokio::time::timeout(
            IO_TIMEOUT,
            remote_walk(remote, &spec.remote_root, &spec.excludes),
        )
        .await
        .map_err(|_| "Walking the server folder timed out")??;
        let (source, destination, way) = match spec.direction {
            Direction::Upload => (local, other.as_slice(), Way::ToRemote),
            Direction::Download => (other.as_slice(), local, Way::ToLocal),
        };
        {
            let mut state = self.0.state.lock().await;
            if let Some(saved) = state.jobs.get_mut(&run.view.id) {
                retain_baselines(&mut saved.baselines, source, destination);
            }
        }
        let mut plan = sync_plan::plan(way, Mode::Additive, source, destination, &spec.excludes);
        let mut held: Vec<String> = plan
            .held
            .iter()
            .filter(|h| !matches!(h.why, Reason::AlreadyMatches | Reason::Excluded(_)))
            .map(|h| format!("{}: {}", h.rel, h.why))
            .collect();
        // A previously synced digest is better evidence than whole-second
        // timestamps: an editor can save same-size bytes twice in one second.
        // It also prevents a later run from adopting somebody else's server
        // edit as its baseline and then overwriting it.
        if spec.direction == Direction::Upload {
            for file in source.iter().filter(|f| !f.is_dir) {
                self.ensure_running(run).await?;
                let Some(baseline) = run.baselines.get(&file.rel) else {
                    if file.len <= MAX_CHECK_BYTES
                        && plan
                            .held
                            .iter()
                            .any(|h| h.rel == file.rel && h.why == Reason::AlreadyMatches)
                    {
                        let path = Path::new(&spec.local_root).join(&file.rel);
                        let original = crate::edit::digest_of(&path)
                            .ok_or("Could not check the source file")?;
                        let server = tokio::time::timeout(
                            IO_TIMEOUT,
                            self.remote_digest(remote, &remote_path(&spec.remote_root, &file.rel)),
                        )
                        .await
                        .map_err(|_| "Checking the server copy timed out")??;
                        if original == server
                            && crate::edit::digest_of(&path).as_ref() == Some(&original)
                        {
                            self.remember_baseline(run, &file.rel, original).await?;
                        } else {
                            held.push(format!("{}: equal size and date but different contents; use an interactive sync to choose", file.rel));
                        }
                    }
                    continue;
                };
                let Some(other) = destination.iter().find(|f| f.rel == file.rel && !f.is_dir)
                else {
                    continue;
                };
                plan.steps.retain(|step| step.rel != file.rel);
                let local_digest =
                    crate::edit::digest_of(&Path::new(&spec.local_root).join(&file.rel))
                        .ok_or("Could not check the watched file")?;
                if &local_digest == baseline {
                    continue;
                }
                if !spec.allow_overwrite || other.len > MAX_CHECK_BYTES {
                    held.push(format!(
                        "{}: replacement is not authorized or too large to verify",
                        file.rel
                    ));
                    continue;
                }
                let current = tokio::time::timeout(
                    IO_TIMEOUT,
                    self.remote_digest(remote, &remote_path(&spec.remote_root, &file.rel)),
                )
                .await
                .map_err(|_| "Checking the server copy timed out")??;
                if &current != baseline {
                    held.push(format!(
                        "{}: the server copy changed since the last sync",
                        file.rel
                    ));
                    continue;
                }
                plan.steps.push(Step {
                    rel: file.rel.clone(),
                    is_dir: false,
                    act: Act::Replace,
                    why: Why::SourceNewer,
                    bytes: file.len,
                    ticked: true,
                });
            }
        }
        let steps: Vec<_> = plan
            .steps
            .into_iter()
            .filter(|step| {
                let known_dates = source
                    .iter()
                    .find(|f| f.rel == step.rel)
                    .is_some_and(|f| f.modified.is_some())
                    && destination
                        .iter()
                        .find(|f| f.rel == step.rel)
                        .is_some_and(|f| f.modified.is_some());
                let allowed = step.ticked
                    && (step.act != Act::Replace
                        || (spec.allow_overwrite
                            && (known_dates || run.baselines.contains_key(&step.rel))));
                if !allowed {
                    held.push(format!(
                        "{}: {}",
                        step.rel,
                        if step.act == Act::Replace && !spec.allow_overwrite {
                            "replacements are not authorized"
                        } else if step.act == Act::Replace
                            && !known_dates
                            && !run.baselines.contains_key(&step.rel)
                        {
                            "the destination's date is unknown"
                        } else {
                            step.why.wording()
                        }
                    ));
                }
                allowed
            })
            .collect();
        let mut completed = 0;
        for rel in sync_plan::folders_needed(&steps) {
            self.ensure_running(run).await?;
            verify_local_root(spec, &run.root)?;
            match spec.direction {
                Direction::Upload => {
                    // Existing directories were fully walked; their existence
                    // is not an operation and needs no queue row.
                    if !other.iter().any(|f| f.rel == rel && f.is_dir) {
                        self.child(
                            run,
                            Op::MakeDir,
                            PathBuf::new(),
                            remote_path(&spec.remote_root, &rel),
                        )
                        .await?;
                    }
                }
                Direction::Download => {
                    local_parent_safe(Path::new(&spec.local_root), &rel)?;
                    let mut path = Path::new(&spec.local_root).to_path_buf();
                    for component in rel.split('/') {
                        path.push(component);
                        match std::fs::symlink_metadata(&path) {
                            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => continue,
                            Ok(_) => {
                                return Err(format!("{} is no longer a folder", path.display()))
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => return Err(e.to_string()),
                        }
                        self.ensure_running(run).await?;
                        let entry = crate::journal::NewEntry::new_folder(
                            crate::journal::Side::Local,
                            spec.host.clone(),
                            path.to_string_lossy().into(),
                        );
                        match std::fs::create_dir(&path) {
                            Ok(()) => {
                                self.0.deps.journal.lock().await.record(entry);
                            }
                            Err(e) => {
                                let reason = format!("Could not create {}: {e}", path.display());
                                self.0
                                    .deps
                                    .journal
                                    .lock()
                                    .await
                                    .record(entry.failed(reason.clone()));
                                return Err(reason);
                            }
                        }
                    }
                }
            }
        }
        for step in steps.iter().filter(|s| !s.is_dir) {
            self.ensure_running(run).await?;
            verify_local_root(spec, &run.root)?;
            local_parent_safe(Path::new(&spec.local_root), &step.rel)?;
            let path = Path::new(&spec.local_root).join(&step.rel);
            let remote_path = remote_path(&spec.remote_root, &step.rel);
            let expected = if step.act == Act::Copy {
                EXPECT_ABSENT.to_owned()
            } else {
                match spec.direction {
                    Direction::Upload => {
                        let size = destination
                            .iter()
                            .find(|f| f.rel == step.rel)
                            .map_or(0, |f| f.len);
                        if size > MAX_CHECK_BYTES {
                            held.push(format!(
                                "{}: the destination is too large to verify automatically",
                                step.rel
                            ));
                            continue;
                        }
                        if let Some(baseline) = run.baselines.get(&step.rel) {
                            baseline.clone()
                        } else {
                            let scanned = destination
                                .iter()
                                .find(|f| f.rel == step.rel)
                                .ok_or("Missing scanned destination")?;
                            check_remote_facts(remote, &remote_path, scanned).await?;
                            let digest = tokio::time::timeout(
                                IO_TIMEOUT,
                                self.remote_digest(remote, &remote_path),
                            )
                            .await
                            .map_err(|_| "Checking the destination timed out")??;
                            check_remote_facts(remote, &remote_path, scanned).await?;
                            digest
                        }
                    }
                    Direction::Download => {
                        let scanned = destination
                            .iter()
                            .find(|f| f.rel == step.rel)
                            .ok_or("Missing scanned destination")?;
                        check_local_facts(&path, scanned)?;
                        let digest = crate::edit::digest_of(&path).ok_or_else(|| {
                            format!("Could not check {} before replacing it", step.rel)
                        })?;
                        check_local_facts(&path, scanned)?;
                        digest
                    }
                }
            };
            let path = if spec.direction == Direction::Upload {
                self.stage_upload(run, &path, &step.rel).await?
            } else {
                path
            };
            self.child(
                run,
                Op::Transfer {
                    direction: spec.direction,
                    and_remove_source: false,
                    only_if_unchanged: Some(expected),
                },
                path,
                remote_path,
            )
            .await?;
            completed += 1;
        }
        let details = held.iter().take(8).cloned().collect::<Vec<_>>().join("; ");
        let more = if held.len() > 8 {
            format!("; and {} more", held.len() - 8)
        } else {
            String::new()
        };
        Ok(format!(
            "Synced {completed} files; {} held for review. {}{}",
            held.len(),
            details,
            more
        ))
    }

    async fn remember_baseline(
        &self,
        run: &Saved,
        rel: &str,
        digest: String,
    ) -> Result<(), String> {
        let mut state = self.0.state.lock().await;
        let saved = state
            .jobs
            .get_mut(&run.view.id)
            .filter(|saved| saved.view.enabled && saved.generation == run.generation)
            .ok_or("This sync was paused or removed")?;
        saved.baselines.insert(rel.to_owned(), digest);
        save(&self.0.path, &state)
    }

    async fn stage_upload(&self, run: &Saved, source: &Path, rel: &str) -> Result<PathBuf, String> {
        let source = source.to_owned();
        let root = self.0.path.with_extension("files");
        let (staged, digest) = tokio::task::spawn_blocking(move || stable_copy(&source, &root))
            .await
            .map_err(|e| e.to_string())??;
        let mut state = self.0.state.lock().await;
        let Some(saved) = state
            .jobs
            .get_mut(&run.view.id)
            .filter(|s| s.view.enabled && s.generation == run.generation)
        else {
            let _ = std::fs::remove_file(&staged);
            return Err("This sync was paused or removed".into());
        };
        saved.staging = Some(staged.clone());
        saved.pending_baseline = Some((rel.to_owned(), digest));
        if let Err(e) = save(&self.0.path, &state) {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
        Ok(staged)
    }

    async fn remote_digest(
        &self,
        remote: &mut dyn Transport,
        path: &str,
    ) -> Result<String, String> {
        let size = remote.size_of(path).await.map_err(|e| e.to_string())?;
        if size > MAX_CHECK_BYTES {
            return Err(
                "The destination is too large to check safely; use an interactive sync".into(),
            );
        }
        crate::commands::remote_digest(remote, path, size).await
    }

    async fn child(
        &self,
        run: &Saved,
        op: Op,
        local: PathBuf,
        remote: String,
    ) -> Result<(), String> {
        // Lock order is always automation -> queue, including Pause/Remove.
        let mut state = self.0.state.lock().await;
        let saved = state
            .jobs
            .get_mut(&run.view.id)
            .ok_or("This sync was removed")?;
        if !saved.view.enabled || saved.generation != run.generation {
            return Err("This sync was paused".into());
        }
        let mut queue = self.0.deps.queue.lock().await;
        let id = queue.enqueue_op(op, run.view.spec.host.clone(), local, remote);
        saved.active_job = Some(id);
        saved.view.status = format!("Syncing — queue operation {id}");
        // Ownership first: interruption between the two files can leave a
        // reference to no job (reported), never an unowned runnable transfer.
        if let Err(e) = save(&self.0.path, &state) {
            queue.remove(id);
            return Err(e);
        }
        if let Err(e) = queue.save(&self.0.deps.path) {
            queue.remove(id);
            return Err(format!("Could not save the transfer queue: {e}"));
        }
        drop(queue);
        drop(state);
        self.0.deps.announce.notify_one();
        self.0.deps.wake.notify_waiters();
        self.wait_child(run.view.id, run.generation, id).await
    }

    async fn wait_child(&self, owner: u64, generation: u64, id: u64) -> Result<(), String> {
        loop {
            {
                let state = self.0.state.lock().await;
                if !state
                    .jobs
                    .get(&owner)
                    .is_some_and(|s| s.view.enabled && s.generation == generation)
                {
                    drop(state);
                    self.cancel_child(Some(id)).await?;
                    self.clear_child(owner, id, false).await;
                    return Err("This sync was paused or removed".into());
                }
            }
            let outcome = {
                let queue = self.0.deps.queue.lock().await;
                match queue.get(id) {
                    None => Some(Err(
                        "The sync's queue operation was cancelled or is missing".into(),
                    )),
                    Some(job) => match &job.state {
                        JobState::Done => Some(Ok(())),
                        JobState::Failed { reason } if !job.will_be_retried() => {
                            Some(Err(reason.clone()))
                        }
                        JobState::Paused => {
                            Some(Err("The sync's queue operation was paused".into()))
                        }
                        _ => None,
                    },
                }
            };
            if let Some(result) = outcome {
                self.cancel_child(Some(id)).await?;
                self.clear_child(owner, id, result.is_ok()).await;
                return result;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn clear_child(&self, owner: u64, id: u64, succeeded: bool) {
        let mut state = self.0.state.lock().await;
        if let Some(saved) = state.jobs.get_mut(&owner) {
            if saved.active_job == Some(id) {
                saved.active_job = None;
                if let Some(path) = saved.staging.take() {
                    let _ = std::fs::remove_file(path);
                }
                if let Some((rel, digest)) = saved.pending_baseline.take() {
                    if succeeded {
                        saved.baselines.insert(rel, digest);
                    }
                }
            }
        }
        if let Err(e) = save(&self.0.path, &state) {
            tracing::error!("{e}");
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn save(path: &Path, state: &State) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let temporary = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    let mut file = std::fs::File::create(&temporary).map_err(|e| e.to_string())?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())?;
    std::fs::rename(&temporary, path).map_err(|e| format!("Could not save syncs: {e}"))
}

fn verify_local_root(spec: &Spec, expected: &RootIdentity) -> Result<(), String> {
    let current = RootIdentity::read(Path::new(&spec.local_root))?;
    if current != *expected {
        return Err("The local folder was replaced or its mount changed; remove and save this sync again after checking the folders".into());
    }
    Ok(())
}

fn remote_path(root: &str, relative: &str) -> String {
    format!("{}/{}", root.trim_end_matches('/'), relative)
}

fn local_parent_safe(root: &Path, relative: &str) -> Result<(), String> {
    let mut path = root.to_path_buf();
    for segment in relative.split('/') {
        if !crate::safe_component(segment) {
            return Err("A tree entry escaped its folder".into());
        }
        path.push(segment);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "{} became a symbolic link; nothing will follow it",
                    path.display()
                ))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

fn local_walk(spec: &Spec, expected: &RootIdentity) -> Result<(Vec<Found>, String), String> {
    verify_local_root(spec, expected)?;
    let root = Path::new(&spec.local_root);
    let mut pending = vec![String::new()];
    let mut found = Vec::new();
    let mut fingerprint = Sha256::new();
    while let Some(relative) = pending.pop() {
        if !relative.is_empty() {
            local_parent_safe(root, &relative)?;
        }
        let listing = std::fs::read_dir(root.join(&relative))
            .map_err(|e| format!("Could not read local folder {relative}: {e}"))?;
        let mut entries = Vec::new();
        for entry in listing {
            if entries.len() >= MAX_ENTRIES {
                return Err(format!(
                    "The local folder exceeds {MAX_ENTRIES} entries; nothing was queued"
                ));
            }
            entries.push(entry.map_err(|e| e.to_string())?);
        }
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "A local filename is not valid UTF-8; the walk is incomplete")?;
            if !crate::safe_component(&name) {
                return Err("Invalid local filename".into());
            }
            if crate::engine::is_transfer_staging(&name) {
                continue;
            }
            let rel = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            if spec.excludes.iter().any(|p| sync_plan::excluded(&rel, p)) {
                continue;
            }
            let meta = std::fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() || (!meta.is_file() && !meta.is_dir()) {
                return Err(format!("{rel} is a symbolic link or special file; exclude it or choose a different folder"));
            }
            if meta.dev() != expected.device {
                return Err(format!(
                    "{rel} crosses into another mount; save it as its own sync"
                ));
            }
            if found.len() >= MAX_ENTRIES {
                return Err(format!(
                    "The local tree exceeds {MAX_ENTRIES} entries; nothing was queued"
                ));
            }
            fingerprint.update(rel.as_bytes());
            fingerprint.update([0]);
            for value in [
                meta.ino(),
                meta.len(),
                meta.mtime() as u64,
                meta.mtime_nsec() as u64,
                meta.ctime() as u64,
                meta.ctime_nsec() as u64,
                u64::from(meta.mode()),
            ] {
                fingerprint.update(value.to_le_bytes());
            }
            found.push(Found {
                rel: rel.clone(),
                is_dir: meta.is_dir(),
                len: meta.len(),
                modified: Some(meta.mtime()),
            });
            if meta.is_dir() {
                pending.push(rel);
            }
        }
    }
    verify_local_root(spec, expected)?;
    Ok((found, format!("{:x}", fingerprint.finalize())))
}

async fn remote_walk(
    remote: &mut dyn Transport,
    root: &str,
    excludes: &[String],
) -> Result<Vec<Found>, String> {
    let canonical = remote
        .realpath(root)
        .await
        .map_err(|e| format!("The server folder is unavailable: {e}"))?;
    if canonical.trim_end_matches('/') != root.trim_end_matches('/') {
        return Err("Use the server folder's real path, without symbolic links".into());
    }
    let mut pending = vec![String::new()];
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut prefetched = std::collections::HashMap::new();
    while let Some(relative) = pending.pop() {
        let path = if relative.is_empty() {
            root.to_owned()
        } else {
            remote_path(root, &relative)
        };
        if !prefetched.contains_key(&path) {
            let mut paths = vec![path.clone()];
            let budget = 4usize.saturating_sub(prefetched.len()).max(1);
            for rel in pending.iter().rev() {
                if paths.len() >= budget {
                    break;
                }
                let other = remote_path(root, rel);
                if !prefetched.contains_key(&other) {
                    paths.push(other);
                }
                if paths.len() == 4 {
                    break;
                }
            }
            for (path, listing) in paths.iter().cloned().zip(remote.list_dirs(&paths).await) {
                prefetched.insert(path, listing);
            }
        }
        let entries = match prefetched.remove(&path) {
            Some(listing) => listing,
            None => remote.list_dir(&path).await,
        }
        .map_err(|e| format!("Could not read server folder {path}: {e}"))?;
        for entry in entries {
            if matches!(entry.name.as_str(), "." | "..")
                || crate::engine::is_transfer_staging(&entry.name)
            {
                continue;
            }
            if !crate::safe_component(&entry.name) {
                return Err("The server returned an unsafe filename; nothing was queued".into());
            }
            let special = entry.is_link_or_special();
            let rel = if relative.is_empty() {
                entry.name
            } else {
                format!("{relative}/{}", entry.name)
            };
            if excludes.iter().any(|p| sync_plan::excluded(&rel, p)) {
                continue;
            }
            if !seen.insert(rel.clone()) {
                return Err(
                    "The server returned duplicate filenames; the walk is ambiguous".into(),
                );
            }
            if special {
                return Err(format!("{rel} is a server symbolic link or special file; exclude it or choose a different folder"));
            }
            // SFTP attributes are optional and FTP has no portable link bit.
            // Checking canonical paths also catches aliases and directory cycles.
            let full = remote_path(root, &rel);
            let actual = remote
                .realpath(&full)
                .await
                .map_err(|e| format!("Could not resolve {rel}: {e}"))?;
            if actual.trim_end_matches('/') != full.trim_end_matches('/') {
                return Err(format!(
                    "{rel} is a server path alias; exclude it or choose a different folder"
                ));
            }
            if found.len() >= MAX_ENTRIES {
                return Err(format!(
                    "The server tree exceeds {MAX_ENTRIES} entries; nothing was queued"
                ));
            }
            found.push(Found {
                rel: rel.clone(),
                is_dir: entry.is_dir,
                len: entry.len,
                modified: entry.modified,
            });
            if entry.is_dir {
                pending.push(rel);
            }
        }
    }
    Ok(found)
}

fn check_local_facts(path: &Path, scanned: &Found) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || meta.len() != scanned.len
        || Some(meta.mtime()) != scanned.modified
    {
        return Err("The local destination changed during the scan; nothing was replaced".into());
    }
    Ok(())
}

async fn check_remote_facts(
    remote: &mut dyn Transport,
    path: &str,
    scanned: &Found,
) -> Result<(), String> {
    let (parent, name) = path.rsplit_once('/').ok_or("Invalid remote path")?;
    let entries = tokio::time::timeout(
        IO_TIMEOUT,
        remote.list_dir(if parent.is_empty() { "/" } else { parent }),
    )
    .await
    .map_err(|_| "Checking the destination timed out")?
    .map_err(|e| e.to_string())?;
    if !entries.iter().any(|entry| {
        entry.name == name
            && !entry.is_dir
            && entry.len == scanned.len
            && entry.modified == scanned.modified
            && !entry.is_link_or_special()
    }) {
        return Err("The server destination changed during the scan; nothing was replaced".into());
    }
    Ok(())
}

fn stable_copy(source: &Path, root: &Path) -> Result<(PathBuf, String), String> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;
    let before = std::fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if !before.is_file() || before.file_type().is_symlink() {
        return Err("The watched source is no longer a regular file".into());
    }
    let stamp = |m: &std::fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    let sequence = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = root.join(format!("{}-{sequence}", std::process::id()));
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| e.to_string())?;
    let result = (|| {
        let mut input = std::fs::File::open(source).map_err(|e| e.to_string())?;
        if stamp(&input.metadata().map_err(|e| e.to_string())?) != stamp(&before) {
            return Err("The watched source changed while it was being opened".into());
        }
        let mut digest = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let count = input.read(&mut buffer).map_err(|e| e.to_string())?;
            if count == 0 {
                break;
            }
            output
                .write_all(&buffer[..count])
                .map_err(|e| e.to_string())?;
            digest.update(&buffer[..count]);
        }
        output.sync_all().map_err(|e| e.to_string())?;
        let after = std::fs::symlink_metadata(source).map_err(|e| e.to_string())?;
        if stamp(&before) != stamp(&after) {
            return Err("The watched source is still changing; this save will be retried after a quiet period".into());
        }
        Ok(format!("{:x}", digest.finalize()))
    })();
    match result {
        Ok(digest) => Ok((path, digest)),
        Err(e) => {
            let _ = std::fs::remove_file(path);
            Err(e)
        }
    }
}

/// Engine precondition for additions. A failed listing cannot prove absence.
pub(crate) async fn check_absent(
    remote: &mut dyn Transport,
    job: &crate::queue::Job,
) -> Result<(), String> {
    match job.op.direction() {
        Some(Direction::Download) => match std::fs::symlink_metadata(&job.local) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("Could not check the local destination: {e}")),
            Ok(_) => Err(
                "The local destination appeared after review. Nothing was replaced. Refresh and choose another name.".into(),
            ),
        },
        _ => {
            let (parent, name) = job
                .remote
                .rsplit_once('/')
                .ok_or("The destination is not an absolute path")?;
            let entries = remote
                .list_dir(if parent.is_empty() { "/" } else { parent })
                .await
                .map_err(|e| format!("Could not check whether the destination exists: {e}"))?;
            if entries.iter().any(|entry| entry.name == name) {
                Err(
                    "The server destination appeared after review. Nothing was replaced. Refresh and choose another name."
                        .into(),
                )
            } else {
                Ok(())
            }
        }
    }
}

pub(crate) fn check_local_digest(path: &Path, expected: &str) -> Result<(), String> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("The local destination became a symbolic link; nothing was replaced".into());
    }
    match crate::edit::digest_of(path) {
        Some(actual) if actual == expected => Ok(()),
        _ => Err("The local destination changed after the sync scan; nothing was replaced".into()),
    }
}

/// Drop the baselines of files that are gone from **both** sides.
///
/// Not from the source alone. A file briefly missing locally (an editor that
/// deletes and recreates, a branch switch, a move out and back) lost its
/// baseline on the one run that missed it. The next run, finding no baseline,
/// planned an ordinary newer-replaces-older step against whatever the server
/// held, and an edit made on the server in the meantime was replaced instead of
/// held as "changed since the last sync". While the server copy is there, the
/// baseline is still the last agreed version of it.
fn retain_baselines(
    baselines: &mut BTreeMap<String, String>,
    source: &[Found],
    destination: &[Found],
) {
    let present: HashSet<&str> = source
        .iter()
        .chain(destination)
        .map(|file| file.rel.as_str())
        .collect();
    baselines.retain(|rel, _| present.contains(rel.as_str()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(root: &Path) -> Spec {
        Spec {
            name: "Work folder".into(),
            host: "test".into(),
            local_root: root.to_string_lossy().into(),
            remote_root: "/srv/work".into(),
            direction: Direction::Upload,
            trigger: Trigger::Interval { seconds: 60 },
            excludes: vec![],
            allow_overwrite: false,
        }
    }

    fn automation(root: &Path) -> Automation {
        let deps = Deps {
            queue: Arc::new(Mutex::new(crate::queue::Queue::new())),
            path: root.join("queue.json"),
            ssh_config: None,
            wake: Arc::new(tokio::sync::Notify::new()),
            announce: Arc::new(tokio::sync::Notify::new()),
            secrets: crate::secrets::Secrets::in_memory_only(),
            journal: Arc::new(Mutex::new(crate::journal::Journal::open(
                root.join("journal.json"),
            ))),
            snapshots: crate::snapshot::Store::new(root.join("snapshots")),
            emitter: None,
        };
        Automation::open(root.join("automation.json"), deps).unwrap()
    }

    #[tokio::test]
    async fn one_bad_saved_sync_does_not_stop_the_others_or_the_daemon() {
        // Any of these used to make `open` fail, and `main` with it: no
        // daemon, so no transfers at all (2026-12-09).
        let dir = tempfile::tempdir().unwrap();
        let good = spec(dir.path());
        let mut broken_rule = spec(dir.path());
        broken_rule.trigger = Trigger::Interval { seconds: 5 };
        let saved = |id: u64, spec: &Spec| {
            serde_json::json!({
                "view": {"id": id, "spec": spec, "enabled": true, "status": "",
                         "last_run": null, "next_run": null},
                "root": {"device": 1, "inode": 1},
                "active_job": null,
            })
        };
        let file = serde_json::json!({
            "next_id": 4,
            "jobs": {
                "1": saved(1, &good),
                "2": saved(2, &broken_rule),
                "3": {"view": {"from": "a newer version"}},
            }
        });
        let path = dir.path().join("automation.json");
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();

        let a = automation(dir.path());
        let listed = a.list().await;
        assert_eq!(listed.len(), 2, "the unreadable entry is left out");
        let ok = listed.iter().find(|v| v.id == 1).unwrap();
        assert!(ok.enabled);
        let off = listed.iter().find(|v| v.id == 2).unwrap();
        assert!(!off.enabled, "kept, and turned off");
        assert!(off.status.starts_with("Turned off:"), "{}", off.status);
        assert!(
            a.set_enabled(2, true).await.is_err(),
            "and it cannot be turned back on while it breaks the rule"
        );
        assert!(
            dir.path().join("automation.json.unreadable").exists(),
            "the file as it was is kept beside it"
        );

        std::fs::write(&path, b"not json").unwrap();
        assert!(automation(dir.path()).list().await.is_empty());
    }

    #[test]
    fn a_file_missing_from_one_side_keeps_its_baseline() {
        // Gone locally for one run (delete-and-recreate, a branch switch) but
        // still on the server: the baseline is still the last agreed version,
        // and dropping it let the next run replace a server edit unheld.
        let mut baselines = BTreeMap::from([
            ("on-server-only".to_owned(), "d1".to_owned()),
            ("on-both".to_owned(), "d2".to_owned()),
            ("on-neither".to_owned(), "d3".to_owned()),
        ]);
        let local = [Found::file("on-both")];
        let server = [Found::file("on-both"), Found::file("on-server-only")];
        retain_baselines(&mut baselines, &local, &server);
        assert_eq!(
            baselines.keys().map(String::as_str).collect::<Vec<_>>(),
            ["on-both", "on-server-only"]
        );
    }

    #[test]
    fn transfer_scratch_names_never_become_watched_user_files() {
        let dir = tempfile::tempdir().unwrap();
        let reserved = [
            ".owlery-upload-AbCd0123456789ef01234567",
            ".owlery-upload-AbCd0123456789ef01234567.filepart",
            ".owlery-download-abc123",
        ];
        for name in reserved {
            assert!(crate::engine::is_transfer_staging(name));
            std::fs::write(dir.path().join(name), "incomplete transfer").unwrap();
        }
        std::fs::write(dir.path().join("notes.filepart"), "real user file").unwrap();
        let spec = spec(dir.path());
        let identity = RootIdentity::read(dir.path()).unwrap();
        let (found, _) = local_walk(&spec, &identity).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rel, "notes.filepart");
        assert!(!crate::engine::is_transfer_staging(
            ".owlery-upload-user-note"
        ));
    }

    #[test]
    fn the_kernel_says_when_a_watched_tree_changed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let found = [Found {
            rel: "sub".into(),
            is_dir: true,
            len: 0,
            modified: None,
        }];
        let n = Notifier::new().expect("inotify");
        assert!(n.watch(dir.path(), &found));
        assert!(n.quiet(), "nothing has happened yet");
        std::fs::write(dir.path().join("sub/new.txt"), b"x").unwrap();
        assert!(!n.quiet(), "a file written two folders down is seen");
        assert!(n.quiet(), "and reading the events clears them");
        std::fs::write(dir.path().join("top.txt"), b"x").unwrap();
        assert!(!n.quiet());
    }

    #[test]
    fn watch_debounces_bursts_and_remembers_changes_during_a_run() {
        let mut watch = Watch::default();
        assert!(!watch.observe("a".into(), 10, 2));
        assert!(!watch.observe("b".into(), 11, 2));
        assert!(!watch.observe("b".into(), 12, 2));
        assert!(watch.observe("b".into(), 13, 2));
        let started = watch.observed.clone();
        assert!(!watch.observe("c".into(), 14, 2));
        watch.synced = started;
        assert!(watch.observe("c".into(), 16, 2));
        watch.synced = watch.observed.clone();
        assert!(!watch.observe("c".into(), 99, 2));
    }

    #[test]
    fn validation_never_accepts_unbounded_rates_or_download_watch() {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = spec(dir.path());
        assert!(spec.validate().is_ok());
        spec.trigger = Trigger::Interval { seconds: 0 };
        assert!(spec.validate().is_err());
        spec.trigger = Trigger::Watch {
            debounce_seconds: 1,
        };
        assert!(spec.validate().is_err());
        spec.trigger = Trigger::Watch {
            debounce_seconds: 2,
        };
        assert!(spec.validate().is_ok());
        spec.direction = Direction::Download;
        assert!(spec.validate().is_err());
        spec.trigger = Trigger::Interval { seconds: 60 };
        spec.remote_root = "/safe/../outside".into();
        assert!(spec.validate().is_err());
    }

    #[test]
    fn automated_sync_requires_sftp() {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = spec(dir.path());
        for host in [
            "ftp://user@example.com",
            "ftps://user@example.com",
            "https://example.com",
        ] {
            spec.host = host.into();
            assert!(spec.validate().is_err());
        }
    }

    #[test]
    fn unavailable_replaced_or_linked_local_root_is_never_an_empty_walk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir(&root).unwrap();
        let spec = spec(&root);
        let identity = RootIdentity::read(&root).unwrap();
        assert!(local_walk(&spec, &identity).unwrap().0.is_empty());
        std::fs::rename(&root, dir.path().join("old")).unwrap();
        assert!(local_walk(&spec, &identity).is_err());
        std::fs::create_dir(&root).unwrap();
        assert!(local_walk(&spec, &identity).is_err());
        std::fs::remove_dir(&root).unwrap();
        std::os::unix::fs::symlink(dir.path().join("old"), &root).unwrap();
        assert!(local_walk(&spec, &identity).is_err());
    }

    #[test]
    fn excluded_links_are_safe_but_other_links_fail_the_entire_walk() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("keep"), "contents").unwrap();
        std::os::unix::fs::symlink("/tmp", dir.path().join("outside")).unwrap();
        let mut spec = spec(dir.path());
        let identity = RootIdentity::read(dir.path()).unwrap();
        assert!(local_walk(&spec, &identity).is_err());
        spec.excludes.push("outside".into());
        let (found, _) = local_walk(&spec, &identity).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rel, "keep");
    }

    #[test]
    fn watcher_notices_same_size_writes_and_atomic_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note");
        std::fs::write(&path, "one").unwrap();
        let spec = spec(dir.path());
        let identity = RootIdentity::read(dir.path()).unwrap();
        let (_, before) = local_walk(&spec, &identity).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        std::fs::write(&path, "two").unwrap();
        let (_, edited) = local_walk(&spec, &identity).unwrap();
        assert_ne!(before, edited);
        let replacement = dir.path().join("new");
        std::fs::write(&replacement, "two").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_ne!(edited, local_walk(&spec, &identity).unwrap().1);
    }

    #[test]
    fn local_guard_refuses_changed_missing_and_symlink_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note");
        std::fs::write(&path, "before").unwrap();
        let expected = crate::edit::digest_of(&path).unwrap();
        assert!(check_local_digest(&path, &expected).is_ok());
        std::fs::write(&path, "edited").unwrap();
        assert!(check_local_digest(&path, &expected).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(check_local_digest(&path, &expected).is_err());
        std::fs::write(dir.path().join("other"), "before").unwrap();
        std::os::unix::fs::symlink("other", &path).unwrap();
        assert!(check_local_digest(&path, &expected).is_err());
    }

    #[test]
    fn queued_upload_reads_a_private_immutable_copy() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("editor");
        let stage_root = dir.path().join("staging");
        std::fs::write(&source, "first save").unwrap();
        let (first, digest) = stable_copy(&source, &stage_root).unwrap();
        std::fs::write(&source, "second save").unwrap();
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first save");
        assert_eq!(crate::edit::digest_of(&first).unwrap(), digest);
        let (second, _) = stable_copy(&source, &stage_root).unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second save");
        assert_eq!(std::fs::metadata(first).unwrap().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn opening_a_second_handle_does_not_clean_up_a_live_staged_source() {
        let dir = tempfile::tempdir().unwrap();
        let service = automation(dir.path());
        let id = service.add(spec(dir.path())).await.unwrap();
        let run = service.begin_run(id, 0).await.unwrap();
        let source = dir.path().join("original");
        std::fs::write(&source, "do not remove my queued copy").unwrap();
        let staged = service
            .stage_upload(&run, &source, "original")
            .await
            .unwrap();
        let second = Automation::open(service.0.path.clone(), service.0.deps.clone()).unwrap();
        assert!(
            staged.exists(),
            "opening has no destructive startup side effects"
        );
        second.clean_staging().await;
        assert!(
            !staged.exists(),
            "only the actual runner retires interrupted pre-enqueue stages"
        );
    }

    #[tokio::test]
    async fn an_id_a_sync_recorded_is_never_given_to_another_job() {
        // The daemon died after saving that sync 1 owns queue job 7 and before
        // the queue itself was saved. Job 7 must not be reissued, or recovery
        // treats whoever gets it as sync 1's operation.
        let dir = tempfile::tempdir().unwrap();
        let service = automation(dir.path());
        let id = service.add(spec(dir.path())).await.unwrap();
        {
            let mut state = service.0.state.lock().await;
            state.jobs.get_mut(&id).unwrap().active_job = Some(7);
            save(&service.0.path, &state).unwrap();
        }
        let deps = Deps {
            queue: Arc::new(Mutex::new(crate::queue::Queue::new())),
            ..service.0.deps.clone()
        };
        let _restored = Automation::open(service.0.path.clone(), deps.clone()).unwrap();
        let next = deps.queue.lock().await.enqueue_op(
            crate::queue::Op::Delete,
            "prod".into(),
            PathBuf::new(),
            "/x".into(),
        );
        assert!(next > 7, "got {next}");
    }

    #[tokio::test]
    async fn successful_upload_baseline_and_staging_ownership_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let service = automation(dir.path());
        let id = service.add(spec(dir.path())).await.unwrap();
        let run = service.begin_run(id, 0).await.unwrap();
        let source = dir.path().join("source");
        std::fs::write(&source, "stable").unwrap();
        let staged = service.stage_upload(&run, &source, "source").await.unwrap();
        {
            let mut state = service.0.state.lock().await;
            state.jobs.get_mut(&id).unwrap().active_job = Some(42);
            save(&service.0.path, &state).unwrap();
        }
        let restored = Automation::open(service.0.path.clone(), service.0.deps.clone()).unwrap();
        assert!(staged.exists());
        restored.clear_child(id, 42, true).await;
        assert!(!staged.exists());
        let expected = crate::edit::digest_of(&source).unwrap();
        assert_eq!(
            restored.0.state.lock().await.jobs[&id].baselines["source"],
            expected
        );
        let again = Automation::open(service.0.path.clone(), service.0.deps.clone()).unwrap();
        assert_eq!(
            again.0.state.lock().await.jobs[&id].baselines["source"],
            expected
        );
    }

    #[tokio::test]
    async fn definitions_and_pause_survive_restart_and_run_now_coalesces() {
        let dir = tempfile::tempdir().unwrap();
        let service = automation(dir.path());
        let id = service.add(spec(dir.path())).await.unwrap();
        service.run_now(id).await.unwrap();
        service.run_now(id).await.unwrap();
        assert!(service.0.state.lock().await.jobs[&id].requested);
        assert_eq!(service.0.deps.queue.lock().await.len(), 0);
        service.set_enabled(id, false).await.unwrap();
        let restored = Automation::open(service.0.path.clone(), service.0.deps.clone()).unwrap();
        assert!(!restored.list().await[0].enabled);
        assert!(restored.run_now(id).await.is_err());
        restored.set_enabled(id, true).await.unwrap();
        assert!(restored
            .due(&restored.0.state.lock().await.jobs[&id].clone())
            .await
            .unwrap());
        restored.remove(id).await.unwrap();
        assert!(
            Automation::open(service.0.path.clone(), service.0.deps.clone())
                .unwrap()
                .list()
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn pause_between_staging_and_enqueue_removes_the_private_copy() {
        let dir = tempfile::tempdir().unwrap();
        let service = automation(dir.path());
        let id = service.add(spec(dir.path())).await.unwrap();
        let run = service.begin_run(id, 0).await.unwrap();
        let source = dir.path().join("original");
        std::fs::write(&source, "keep").unwrap();
        let staged = service
            .stage_upload(&run, &source, "original")
            .await
            .unwrap();
        service.set_enabled(id, false).await.unwrap();
        assert!(!staged.exists());
        assert_eq!(std::fs::read_to_string(source).unwrap(), "keep");
    }

    #[tokio::test]
    async fn pause_invalidates_an_in_flight_scan_before_it_can_enqueue() {
        let dir = tempfile::tempdir().unwrap();
        let service = automation(dir.path());
        let id = service.add(spec(dir.path())).await.unwrap();
        let run = service.begin_run(id, 0).await.unwrap();
        service.set_enabled(id, false).await.unwrap();
        assert!(service
            .child(&run, Op::MakeDir, PathBuf::new(), "/srv/new".into())
            .await
            .is_err());
        assert_eq!(service.0.deps.queue.lock().await.len(), 0);
        service.finish(&run, Ok("Done".into()), true).await;
        assert_eq!(service.list().await[0].status, "Paused");
    }

    #[tokio::test]
    async fn run_now_requested_during_completion_is_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let service = automation(dir.path());
        let id = service.add(spec(dir.path())).await.unwrap();
        let run = service.begin_run(id, 0).await.unwrap();
        service.run_now(id).await.unwrap();
        service.finish(&run, Ok("Done".into()), true).await;
        let saved = service.0.state.lock().await.jobs[&id].clone();
        assert!(service.due(&saved).await.unwrap());
    }

    #[tokio::test]
    async fn completion_schedules_one_future_run_instead_of_catching_up() {
        let dir = tempfile::tempdir().unwrap();
        let service = automation(dir.path());
        let id = service.add(spec(dir.path())).await.unwrap();
        let run = service.begin_run(id, 0).await.unwrap();
        service.finish(&run, Ok("Done".into()), true).await;
        let saved = service.0.state.lock().await.jobs[&id].clone();
        assert!(saved.view.next_run.unwrap() >= now() + 59);
        assert!(!service.due(&saved).await.unwrap());
    }
}

#[cfg(test)]
#[path = "../../owlery-transport/tests/support/walk_transport.rs"]
mod walk_fixture;
#[cfg(test)]
mod prefetch_tests {
    use super::*;
    #[tokio::test]
    async fn remote_walk_batches_siblings_without_accumulating_cached_listings() {
        let mut remote = walk_fixture::WalkTransport::default();
        let found = remote_walk(&mut remote, "/root", &[]).await.unwrap();
        assert!(found.len() > 20);
        assert_eq!(remote.batches[0].len(), 1);
        assert_eq!(remote.batches[1].len(), 4);
        assert_eq!(
            remote.batches[2].len(),
            1,
            "three cached siblings leave only one free slot"
        );
        let requested = remote
            .batches
            .iter()
            .flatten()
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            requested.len(),
            remote.batches.iter().map(Vec::len).sum::<usize>()
        );
    }
    #[tokio::test]
    async fn a_prefetched_error_blocks_automation_and_exclusions_spare_it() {
        let mut remote = walk_fixture::WalkTransport {
            fail: Some("/root/b".into()),
            ..Default::default()
        };
        let error = remote_walk(&mut remote, "/root", &[]).await.unwrap_err();
        assert!(error.contains("/root/b"));
        let mut remote = walk_fixture::WalkTransport {
            fail: Some("/root/b".into()),
            ..Default::default()
        };
        assert!(remote_walk(&mut remote, "/root", &["b".into()])
            .await
            .is_ok());
        assert!(!remote.batches.iter().flatten().any(|p| p == "/root/b"));
    }
}
