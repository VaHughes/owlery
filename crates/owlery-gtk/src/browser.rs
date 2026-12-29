// SPDX-License-Identifier: GPL-3.0-or-later

//! The dual-pane window: local on the left, remote on the right.
//!
//! Widgets only — what a row says lives in [`crate::browse_view`], what a queue
//! row says lives in [`crate::queue_view`], and both are tested with no display.
//!
//! **The two panes are peers.** They are the same widget over the same [`Entry`]
//! values in the same order, differing only in where the listing came from. That
//! is what makes the transfer rule a one-liner in both directions: activating a
//! file sends it to *the other pane's current directory*. A design where the
//! panes were separate code would have to state that rule twice and would get it
//! subtly different, which is the documented ForkLift complaint about panes that
//! silently swap sides.
//!
//! **The window transfers nothing.** It asks the daemon and watches. Closing it
//! mid-transfer is harmless only for as long as that stays true.

use gtk4::gio;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Box as GBox, Button, Image, Label, ListBox, ListBoxRow, Orientation,
    PolicyType, ProgressBar, ScrolledWindow, SelectionMode,
};
use owlery_daemon::service::JobView;
use owlery_transport::{describe, Entry, SystemSsh, Target, Transport};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::sync::Mutex;

use crate::bookmarks::{Bookmark, Bookmarks};
use crate::browse_view::{self, child_of, parent_of, Kind, Listing, Listings, Navigation, Row};
use crate::conflict;
use crate::drag;
use crate::files_view::{self, Batch};
use crate::hints_view;
use crate::history_view;
use crate::keymap;
use crate::keys::{deliberate_activation, Mods};
use crate::local;
use crate::measure::{self, Halt, Tally, Watch};
use crate::queue::{Intent, QueueClient};
use crate::queue_view::{self, JobRow, Panel};
use crate::tabs::Tab;
use crate::tabs_view::{Chrome, Place};
use crate::transfer_plan::{self, Found};
use crate::window::{shell, text};
use owlery_daemon::queue::Direction;

/// Where a navigation landed: the path resolved by whoever owns the filesystem,
/// and its contents.
///
/// The error is already a sentence. Both sides fail for different reasons in
/// different types, and flattening at the source keeps the pane from having to
/// know either — the remote side has run `describe()` over its cause chain by
/// the time it gets here.
pub type Landed = Result<(String, Vec<Entry>), String>;

/// Which half of the window. Not a cosmetic label: it decides the direction of
/// a transfer, so it is a value rather than a string comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Local,
    Remote,
}

impl Side {
    const fn badge(self) -> &'static str {
        match self {
            Side::Local => "LOCAL",
            Side::Remote => "REMOTE",
        }
    }
}

/// All occupied destination names, including the ones that a new numbered
/// copy might otherwise reuse.
pub type Existing = Result<BTreeMap<String, transfer_plan::Facts>, String>;

/// What a walk already knows about an entry before it looks at it.
///
/// Named apart from `browse_view::Kind`, which is about what a *row* is; this is
/// about how much a walk can skip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalkKind {
    Dir,
    /// A file, with the size and modification time the listing gave for it.
    /// Carried through the walk
    /// rather than looked up again: a `stat` per file is the round trip this
    /// walk was rewritten to stop making, and a delete needs the size to say
    /// whether it can keep a copy.
    File(u64, Option<i64>),
}

/// What every operation on a closed session says.
const CLOSED: &str = "that connection has been closed";

/// Everything a walk turned up, or why it stopped.
pub type Walked = Result<Vec<Found>, String>;

/// Count folders made ready before the first failure.
pub type FoldersReady = Result<(), (usize, String)>;

/// What a measurement came to, and whether it saw everything.
pub type Measured = Result<(Tally, Option<Halt>), String>;

/// Refuse rather than hang. Selecting a home directory or `/` is one keystroke
/// away, and a walk with no ceiling turns that into a window that never comes
/// back — with the SFTP session held the whole time.
const MAX_WALK_ENTRIES: usize = 50_000;
/// Deep enough for any real tree, shallow enough that a symlink loop the
/// visited-set misses still terminates.
const MAX_WALK_DEPTH: usize = 64;

/// Something a pane can list. One trait, two implementations, so the pane widget
/// never branches on which side it is showing.
pub trait Browsable {
    /// Resolve `path`, then list it. Resolving first is what lets the header
    /// show a real path rather than one the UI assembled.
    fn navigate(&self, path: String) -> oneshot::Receiver<Landed>;

    /// A fresh walk of the selection, or all of `root` for a sync.
    ///
    /// Relative, so the result can be replanted anywhere — the planner joins it
    /// onto whichever destination the *other* pane is showing, and neither side
    /// has to know about the other's paths.
    fn walk(&self, root: String, names: Option<Vec<String>>) -> oneshot::Receiver<Walked>;

    /// Add up everything under `names` in `root`, reporting into `watch` as it
    /// goes and stopping when it says to.
    ///
    /// The same walk as [`Browsable::walk`] — same guards, same session — but
    /// it keeps a count instead of a list, and it can be watched and stopped,
    /// which a copy's walk never needed to be. Over SFTP this is a round trip
    /// per directory, which is exactly why it is a separate, deliberate action
    /// rather than something a listing does on arrival.
    fn measure(
        &self,
        root: String,
        names: Vec<String>,
        watch: Watch,
    ) -> oneshot::Receiver<Measured>;

    /// Make these directories, shallowest first. Already existing is success.
    fn create_dirs(&self, dirs: Vec<String>) -> oneshot::Receiver<FoldersReady>;

    /// Which of `paths` already exist.
    ///
    /// Asked before anything is queued, because staging through `.filepart` and
    /// renaming replaces a file without a word — and "it never eats their work"
    /// is the reason people give for staying with clients
    /// they otherwise dislike.
    ///
    /// A failed check is a refusal. It must never silently authorise a replace.
    fn existing(&self, check: transfer_plan::DestinationCheck) -> oneshot::Receiver<Existing>;
}

// ---------------------------------------------------------------------------
// The two sources
// ---------------------------------------------------------------------------

/// A live SFTP session, callable from the GTK thread.
///
/// The transport never leaves the tokio runtime: it is `Send` but not `Sync` and
/// every call takes `&mut self`, so it lives behind a mutex there and the GTK
/// thread holds only a handle. Sequencing falls out of the mutex — two
/// navigations racing cannot interleave two `list_dir` calls on one connection,
/// which the SFTP client would not survive.
#[derive(Clone)]
pub struct Session {
    pub(crate) rt: Handle,
    /// `None` once closed.
    ///
    /// An `Option` rather than a bare `Box`, because closing must not depend on
    /// being the last owner. It used to: `close` did `Arc::try_unwrap`, and the
    /// window holds two clones by construction — one on `Browser` and one inside
    /// the remote pane's `Box<dyn Browsable>` — so the unwrap could never
    /// succeed and the `ssh` child outlived every host switch. Taking the
    /// transport out under the lock closes it whoever is asking, and the other
    /// clones then see a closed session, which is the truth.
    transport: Arc<Mutex<Option<Box<dyn Transport>>>>,
}

/// A freshly opened session, plus where it landed.
pub type Opened = Result<(Session, String, Vec<Entry>), OpenError>;

pub enum OpenError {
    Connect(String),
    Folder(String),
}

impl Session {
    /// Connect, then find out where the server put us.
    ///
    /// Both halves arrive together, because a pane with a listing and no path —
    /// or a path and no listing — is not a state worth being able to render.
    pub fn open(rt: Handle, target: Target, start: String) -> tokio::task::JoinHandle<Opened> {
        let handle = rt.clone();
        rt.spawn(async move {
            let before = crate::secrets::credential_uses(&target.host).await;
            let mut t = match open_transport(&target).await {
                Ok(t) => t,
                Err(reason) => {
                    crate::secrets::retry_after(&target.host, before).await;
                    return Err(OpenError::Connect(reason));
                }
            };
            let start = if start == "."
                && matches!(
                    target.destination(),
                    Ok(owlery_transport::Destination::S3(_)
                        | owlery_transport::Destination::WebDav(_))
                ) {
                "/"
            } else {
                &start
            };
            let folder_error = |e| OpenError::Folder(sentence(e));
            let here = t.realpath(start).await.map_err(folder_error)?;
            let entries = t.list_dir(&here).await.map_err(folder_error)?;
            Ok((
                Session {
                    rt: handle,
                    transport: Arc::new(Mutex::new(Some(t))),
                },
                here,
                entries,
            ))
        })
    }
}

/// The sentence goes on screen; the cause chain goes to the log. Losing either
/// has cost real time — a user cannot act on library boilerplate, and a bug
/// report cannot be chased without it.
fn sentence(e: owlery_transport::TransportError) -> String {
    tracing::warn!(cause = %describe(&e), "transport failure");
    owlery_transport::plain(&e)
}

/// The window's own session to `target`, whichever arm it names.
///
/// The SSH arm spawns `ssh`, which asks the daemon for anything it needs. FTP
/// has no such hook, so the window asks the daemon for the password itself —
/// the daemon is still the only thing that stores one and the only thing that
/// puts a prompt on screen; what widens is that the answer passes through this
/// process on its way to the transport, which invariant 5 now says.
async fn open_transport(target: &Target) -> Result<Box<dyn Transport>, String> {
    let destination = target.destination().map_err(|e| e.to_string())?;
    let opened = match destination {
        owlery_transport::Destination::Ssh(target) => SystemSsh::connect(target)
            .await
            .map(|t| Box::new(t) as Box<dyn Transport>),
        owlery_transport::Destination::Ftp(address) => {
            let password =
                crate::secrets::password_for(&address.render(), &address.prompt()).await?;
            owlery_transport::Ftp::connect(&address.target(&password))
                .await
                .map(|t| Box::new(t) as Box<dyn Transport>)
        }
        owlery_transport::Destination::S3(address) => {
            let password =
                crate::secrets::password_for(&address.render(), &address.prompt()).await?;
            owlery_transport::S3::connect(&address, &password)
                .await
                .map(|t| Box::new(t) as Box<dyn Transport>)
        }
        owlery_transport::Destination::WebDav(address) => {
            let password =
                crate::secrets::password_for(&address.render(), &address.prompt()).await?;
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
    opened.map_err(sentence)
}

impl Session {
    /// Shut the ssh session down.
    ///
    /// Consuming, and best-effort: if a walk or a listing is still holding the
    /// transport the `Arc` will not come apart, and the session is then closed by
    /// being dropped when that task finishes. Either way no `ssh` is left behind.
    ///
    /// Done inside a spawned task because `openssh-sftp-client` 0.15.8 panics
    /// when closing a session that is already dead — `Arc::try_unwrap().unwrap()`
    /// in its own `close` — and closing a session *because* it failed is the
    /// common case. A panic in a spawned task is a `JoinError`; a panic on the
    /// runtime's own path is the process.
    pub fn close(self) {
        let rt = self.rt.clone();
        let transport = Arc::clone(&self.transport);
        rt.spawn(async move {
            // Taken out under the lock: any clone that wakes up afterwards finds
            // `None` and reports a closed session, which is what it is.
            let taken = transport.lock().await.take();
            if let Some(t) = taken {
                let _ = t.close().await;
            }
        });
    }
}

/// Take the type, size and modification time from the same current listing.
/// Never guess that a failed directory read means the selection was a file.
/// Even the first level needs this check: opening a directory link with
/// OPENDIR would follow it and put the target's children in a delete plan.
fn walk_entries(
    dir: &str,
    entries: Vec<Entry>,
    selected: Option<Vec<String>>,
) -> Result<Vec<(String, WalkKind)>, Halt> {
    let mut wanted = selected.map(|names| names.into_iter().collect::<HashSet<_>>());
    let mut seen = HashSet::new();
    let mut children = Vec::new();
    for entry in entries {
        if owlery_daemon::engine::is_transfer_staging(&entry.name) {
            // An explicit selection stays in `wanted` and fails closed below.
            continue;
        }
        if !owlery_transport::is_entry_name(&entry.name) || !seen.insert(entry.name.clone()) {
            return Err(Halt::Incomplete(format!(
                "Ambiguous names in {dir}. Refresh and check this folder."
            )));
        }
        if wanted
            .as_mut()
            .is_some_and(|names| !names.remove(&entry.name))
        {
            continue;
        }
        if entry.is_link_or_special() {
            return Err(Halt::special(&child_of(dir, &entry.name)));
        }
        let kind = if entry.is_dir {
            WalkKind::Dir
        } else {
            WalkKind::File(entry.len, entry.modified)
        };
        children.push((entry.name, kind));
    }
    if wanted.is_some_and(|names| !names.is_empty()) {
        return Err(Halt::Incomplete(format!(
            "The selection in {dir} changed. Refresh and select it again."
        )));
    }
    Ok(children)
}

/// Walk in display order with bounded, parallel directory reads. A measurement
/// may report a lower bound, but a partial plan is never sent to the daemon.
async fn walk_remote(
    t: &mut Box<dyn Transport>,
    root: &str,
    names: Option<Vec<String>>,
    watch: &mut Watch,
    sink: &mut (dyn FnMut(&Found) + Send),
) -> Option<Halt> {
    let mut seen = 0usize;
    let mut tally = Tally::default();
    let mut visited: HashSet<String> = HashSet::new();
    if watch.stopped() {
        return Some(Halt::Stopped);
    }
    let entries = match t.list_dir(root).await {
        Ok(entries) => entries,
        Err(e) => return Some(Halt::Incomplete(sentence(e))),
    };
    let mut pending: Vec<_> = match walk_entries(root, entries, names) {
        Ok(children) => children
            .into_iter()
            .rev()
            .map(|(name, kind)| (name, 0usize, kind))
            .collect(),
        Err(reason) => return Some(reason),
    };

    let mut prefetched = std::collections::HashMap::new();
    while let Some((rel, depth, kind)) = pending.pop() {
        if seen >= MAX_WALK_ENTRIES {
            return Some(Halt::TooMany(MAX_WALK_ENTRIES));
        }
        if watch.stopped() {
            return Some(Halt::Stopped);
        }
        let abs = browse_view::child_of(root, &rel);

        if let WalkKind::File(len, changed) = kind {
            let f = Found::file(&rel).sized(len).changed(changed);
            seen += 1;
            tally.add(&f);
            sink(&f);
            continue;
        }

        // One batch per missing directory, including independent siblings.
        // Transport implementations bound concurrency; every failure retains
        // its own path and is handled exactly like a serial listing failure.
        if !prefetched.contains_key(&abs) {
            let mut paths = vec![abs.clone()];
            let budget = 4usize.saturating_sub(prefetched.len()).max(1);
            for (rel, _, kind) in pending.iter().rev() {
                if paths.len() >= budget {
                    break;
                }
                if !matches!(kind, WalkKind::File(..)) {
                    let path = browse_view::child_of(root, rel);
                    if !prefetched.contains_key(&path) && !paths.contains(&path) {
                        paths.push(path);
                    }
                    if paths.len() == 4 {
                        break;
                    }
                }
            }
            for (path, listing) in paths.iter().cloned().zip(t.list_dirs(&paths).await) {
                prefetched.insert(path, listing);
            }
        }
        let listing = match prefetched.remove(&abs) {
            Some(listing) => listing,
            None => t.list_dir(&abs).await,
        };
        let entries = match listing {
            Ok(entries) => entries,
            Err(e) => return Some(Halt::Incomplete(sentence(e))),
        };
        if depth >= MAX_WALK_DEPTH {
            return Some(Halt::depth(&rel));
        }
        let real = match t.realpath(&abs).await {
            Ok(real) => real,
            Err(e) => return Some(Halt::Incomplete(sentence(e))),
        };
        if real.trim_end_matches('/') != abs.trim_end_matches('/') || !visited.insert(real) {
            return Some(Halt::special(&abs));
        }
        let children = match walk_entries(&abs, entries, None) {
            Ok(children) => children,
            Err(reason) => return Some(reason),
        };
        let f = Found::dir(&rel);
        seen += 1;
        tally.add(&f);
        sink(&f);
        watch.note(tally);
        for (name, kind) in children.into_iter().rev() {
            pending.push((child_of(&rel, &name), depth + 1, kind));
        }
    }
    None
}

impl Browsable for Session {
    fn walk(&self, root: String, names: Option<Vec<String>>) -> oneshot::Receiver<Walked> {
        let (tx, rx) = oneshot::channel();
        let transport = Arc::clone(&self.transport);
        self.rt.spawn(async move {
            let mut guard = transport.lock().await;
            let Some(t) = guard.as_mut() else {
                let _ = tx.send(Err(CLOSED.to_owned()));
                return;
            };
            let mut found = Vec::new();
            let halt = walk_remote(t, &root, names, &mut Watch::none(), &mut |f| {
                found.push(f.clone());
            })
            .await;
            let result = halt.map_or(Ok(found), |reason| Err(reason.reason()));
            let _ = tx.send(result);
        });
        rx
    }

    fn measure(
        &self,
        root: String,
        names: Vec<String>,
        mut watch: Watch,
    ) -> oneshot::Receiver<Measured> {
        let (tx, rx) = oneshot::channel();
        let transport = Arc::clone(&self.transport);
        self.rt.spawn(async move {
            let mut guard = transport.lock().await;
            let Some(t) = guard.as_mut() else {
                let _ = tx.send(Err(CLOSED.to_owned()));
                return;
            };
            let mut tally = Tally::default();
            let halt = walk_remote(t, &root, Some(names), &mut watch, &mut |f| tally.add(f)).await;
            let _ = tx.send(Ok((tally, halt)));
        });
        rx
    }

    fn create_dirs(&self, dirs: Vec<String>) -> oneshot::Receiver<FoldersReady> {
        let (tx, rx) = oneshot::channel();
        let transport = Arc::clone(&self.transport);
        self.rt.spawn(async move {
            let mut guard = transport.lock().await;
            let Some(t) = guard.as_mut() else {
                let _ = tx.send(Err((0, CLOSED.to_owned())));
                return;
            };
            let mut result = Ok(());
            for (done, dir) in dirs.into_iter().enumerate() {
                if let Err(e) = t.create_dir(&dir).await {
                    tracing::warn!(cause = %describe(&e), "transport failure");
                    result = Err((done, owlery_transport::plain(&e)));
                    break;
                }
            }
            let _ = tx.send(result);
        });
        rx
    }

    fn existing(&self, mut check: transfer_plan::DestinationCheck) -> oneshot::Receiver<Existing> {
        let (tx, rx) = oneshot::channel();
        let transport = Arc::clone(&self.transport);
        self.rt.spawn(async move {
            let result = async {
                let mut guard = transport.lock().await;
                let t = guard.as_mut().ok_or(CLOSED)?;
                while let Some(dir) = check.next_dir() {
                    let entries = t.list_dir(&dir).await.map_err(sentence)?;
                    for entry in entries {
                        check.see(&dir, &entry)?;
                    }
                }
                Ok(check.finish())
            }
            .await;
            let _ = tx.send(result);
        });
        rx
    }

    fn navigate(&self, path: String) -> oneshot::Receiver<Landed> {
        let (tx, rx) = oneshot::channel();
        let transport = Arc::clone(&self.transport);
        self.rt.spawn(async move {
            let mut guard = transport.lock().await;
            let Some(t) = guard.as_mut() else {
                let _ = tx.send(Err(CLOSED.to_owned()));
                return;
            };
            let result = async {
                // Resolved first so the header shows the server's spelling: a
                // `..` we appended comes back collapsed, and a symlinked
                // directory reports where it actually leads. The listing is what
                // proves the place exists — `realpath` alone would happily name
                // somewhere that does not.
                let resolved = t.realpath(&path).await?;
                let entries = t.list_dir(&resolved).await?;
                Ok((resolved, entries))
            }
            .await
            // The sentence goes on screen; the cause chain goes to the log.
            // Losing either has cost real time — a user cannot act on library
            // boilerplate, and a bug report cannot be chased without it.
            .map_err(|e: owlery_transport::TransportError| {
                tracing::warn!(cause = %describe(&e), "transport failure");
                owlery_transport::plain(&e)
            });
            let _ = tx.send(result);
        });
        rx
    }
}

/// The local filesystem.
#[derive(Clone)]
pub struct LocalFs {
    rt: Handle,
}

impl LocalFs {
    #[must_use]
    pub const fn new(rt: Handle) -> LocalFs {
        LocalFs { rt }
    }
}

impl Browsable for LocalFs {
    fn walk(&self, root: String, names: Option<Vec<String>>) -> oneshot::Receiver<Walked> {
        let (tx, rx) = oneshot::channel();
        self.rt.spawn_blocking(move || {
            let root = Path::new(&root);
            let names = match names {
                Some(names) => names,
                None => match local::list_dir(root) {
                    Ok(entries) => entries.into_iter().map(|entry| entry.name).collect(),
                    Err(e) => {
                        let _ = tx.send(Err(format!("Could not read {}. {e}", root.display())));
                        return;
                    }
                },
            };
            let _ = tx.send(local::walk(root, &names, MAX_WALK_ENTRIES, MAX_WALK_DEPTH));
        });
        rx
    }

    fn measure(
        &self,
        root: String,
        names: Vec<String>,
        mut watch: Watch,
    ) -> oneshot::Receiver<Measured> {
        let (tx, rx) = oneshot::channel();
        self.rt.spawn_blocking(move || {
            let mut tally = Tally::default();
            let halt = local::walk_into(
                Path::new(&root),
                &names,
                MAX_WALK_ENTRIES,
                MAX_WALK_DEPTH,
                &mut watch,
                &mut |f| tally.add(f),
            );
            let _ = tx.send(Ok((tally, halt)));
        });
        rx
    }

    fn create_dirs(&self, dirs: Vec<String>) -> oneshot::Receiver<FoldersReady> {
        let (tx, rx) = oneshot::channel();
        self.rt.spawn_blocking(move || {
            let result = dirs.iter().enumerate().try_for_each(|(done, d)| {
                std::fs::create_dir_all(d).map_err(|e| (done, format!("Could not create {d}: {e}")))
            });
            let _ = tx.send(result);
        });
        rx
    }

    fn existing(&self, mut check: transfer_plan::DestinationCheck) -> oneshot::Receiver<Existing> {
        let (tx, rx) = oneshot::channel();
        self.rt.spawn_blocking(move || {
            let result = (|| {
                while let Some(dir) = check.next_dir() {
                    let failed = |e| format!("Could not check the destination folder {dir}: {e}");
                    for entry in std::fs::read_dir(&dir).map_err(failed)? {
                        let entry = entry.map_err(failed)?;
                        // An unrepresentable name cannot equal a UTF-8 target.
                        let Ok(name) = entry.file_name().into_string() else {
                            continue;
                        };
                        // DirEntry::metadata does not follow links. A broken link
                        // is occupied too, and a directory link is not a folder
                        // we can safely merge into.
                        let meta = entry.metadata().map_err(failed)?;
                        check.see(
                            &dir,
                            &Entry {
                                name,
                                len: meta.len(),
                                is_dir: meta.is_dir(),
                                mode: Some(std::os::unix::fs::MetadataExt::mode(&meta)),
                                modified: local::modified_secs(&meta),
                            },
                        )?;
                    }
                }
                Ok(check.finish())
            })();
            let _ = tx.send(result);
        });
        rx
    }

    fn navigate(&self, path: String) -> oneshot::Receiver<Landed> {
        let (tx, rx) = oneshot::channel();
        // `spawn_blocking`, not `spawn`: `read_dir` on a sleeping disk or an
        // automounted share blocks for seconds, and doing it on a runtime worker
        // would stall every other task including the SFTP session.
        self.rt.spawn_blocking(move || {
            let p = PathBuf::from(&path);
            let result = local::realpath(&p)
                .and_then(|resolved| {
                    let entries = local::list_dir(&resolved)?;
                    let path = resolved.into_os_string().into_string().map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "This path is not valid UTF-8.",
                        )
                    })?;
                    Ok((path, entries))
                })
                .map_err(|e| format!("could not open {path}: {e}"));
            let _ = tx.send(result);
        });
        rx
    }
}

// ---------------------------------------------------------------------------
// A pane
// ---------------------------------------------------------------------------

struct Pane {
    side: Side,
    source: Box<dyn Browsable>,
    /// Whether this pane has ever had rows. Only the first listing pulls the
    /// keyboard in; see `draw`.
    arrived: Cell<bool>,
    /// Where this pane is. The one piece of navigation state, so there is
    /// nowhere for a second copy to disagree with it.
    path: RefCell<String>,
    folder_id: Cell<u64>,
    /// Everything in the directory. The filter renders a subset of this and
    /// never edits it, so clearing the filter costs nothing and cannot get the
    /// listing wrong.
    all: RefCell<Vec<Row>>,
    /// The rows on screen, indexed like the list box, so an activation resolves
    /// to what the user actually clicked.
    rows: RefCell<Vec<Row>>,
    /// What has been typed into this pane, as a type-ahead. Empty means the
    /// keyboard has not spelled anything out. It selects a row rather than
    /// hiding the rest — see [`browse_view::jump_target`] for why that changed.
    typed: RefCell<String>,
    /// When the last letter was typed, so a pause can start a new word instead
    /// of extending the last one. `None` until something is typed.
    typed_at: Cell<Option<std::time::Instant>>,
    typed_label: Label,
    list: ListBox,
    header_path: Label,
    /// The listing exactly as the transport gave it. Kept beside the view rows
    /// because comparison needs sizes and times, which `Row` deliberately does
    /// not carry — it is what a pane *draws*, and drawing is not what this is
    /// for.
    entries: RefCell<Vec<Entry>>,
    up: Button,
    /// The clickable path. Rebuilt on every landing from
    /// [`crate::path_bar::trail`], which decides what a deep path folds to.
    crumbs: GBox,
    /// Where this pane has been, most recent first. Session-only: a restored
    /// history mostly points at hosts you are no longer connected to, and the
    /// durable version of that is a bookmark.
    history: RefCell<crate::path_bar::History>,
    /// What `~` means *on this side*. The local home for the local pane; for
    /// the remote one, the directory the server resolved at connect — invariant
    /// 6, the panes are peers, so neither borrows the other's idea of home.
    /// `None` until the first listing lands, which is why `path_bar::resolve`
    /// takes it as an argument and refuses rather than guessing.
    home: RefCell<Option<String>>,
    /// Set once both panes exist, because activating a row in one of them is a
    /// statement about the other.
    browser: RefCell<Weak<Browser>>,
    listings: RefCell<Listings>,
    /// What the size column says for the folders that have been measured, by
    /// name. Cleared on every landing: a measurement is about the directory
    /// it was taken in, and carrying it to a directory with a folder of the
    /// same name would put a true number in the wrong row.
    measured: RefCell<BTreeMap<String, String>>,
    /// The stop flag of the measurement running in this pane, if one is.
    ///
    /// One at a time per pane, because the walk holds the session, and a
    /// second one would only queue behind the first with nothing to show.
    measuring: RefCell<Option<Arc<AtomicBool>>>,
}

impl Pane {
    fn here(&self) -> String {
        self.path.borrow().clone()
    }

    /// Is the last keystroke recent enough that the next one continues the
    /// same word?
    ///
    /// A type-ahead buffer that never expires is worse than none: "Movies" now
    /// and "TV" a minute later becomes a hunt for "MoviesTV", which matches
    /// nothing and reads as a broken window. Every file manager that does
    /// type-ahead resets on a pause, and one second is the usual figure.
    ///
    /// Asked of the clock on each keystroke rather than run off a timer — a
    /// timer would have to be cancelled when the pane goes away, and this
    /// needs no cleanup and no `glib` main-loop source.
    fn typed_recently(&self) -> bool {
        const SAME_WORD: std::time::Duration = std::time::Duration::from_secs(1);
        self.typed_at
            .get()
            .is_some_and(|at| at.elapsed() < SAME_WORD)
    }
}

impl Browser {
    /// The window, for parenting a dialog.
    fn window(&self) -> ApplicationWindow {
        self.window.clone()
    }

    /// Is the bookmark sidebar folded away?
    ///
    /// Asked of the widget rather than kept in a `Cell` beside it. One fact,
    /// one place: a cached copy is a second answer that can disagree with what
    /// is on screen, and the thing that decides whether Tab lands here must
    /// not be able to be wrong about whether there is anything to land on.
    fn sidebar_collapsed(&self) -> bool {
        !self.sidebar_body.get_visible()
    }
}

/// The window.
struct Browser {
    rt: Handle,
    /// Kept so the window can go back to the connect sheet, and so dialogs have
    /// something to be modal over. Without a way back,
    /// changing host means quitting and relaunching — a dead end in the one
    /// screen the app spends all its time on.
    window: ApplicationWindow,
    /// The tab this browser fills. Going back to the sheet, and opening a
    /// bookmark on another host, both go through it.
    tab: Weak<Tab>,
    tab_id: u64,
    host: String,
    /// Passed through to the sheet, so going back lists the same hosts.
    config_file: Option<PathBuf>,
    /// A handle on the live session, so it can be closed on the way out rather
    /// than left for the drop order to deal with.
    session: Session,
    local: Rc<Pane>,
    remote: Rc<Pane>,

    /// The saved places, and the widgets that show them.
    bookmarks: RefCell<Bookmarks>,
    bookmark_list: ListBox,
    /// The real index in the list for each visible row. The sidebar filters, so
    /// a row's position is not its identity — acting on the position is how you
    /// delete the wrong bookmark.
    /// Which bookmark each visible sidebar row is, indexed like the list box.
    ///
    /// `None` is a folder heading. Headings are rows in the list — GTK counts
    /// them in `index()` whether they are selectable or not — so the mapping
    /// has to have a slot for them or every bookmark below the first folder
    /// resolves to the wrong one.
    bookmark_rows: RefCell<Vec<Option<usize>>>,
    /// What has been typed into the sidebar. Empty means no filter.
    bookmark_filter: RefCell<String>,
    bookmark_filter_label: Label,
    bookmark_note: Label,
    /// The whole sidebar, kept so folding it can put a class on the thing CSS
    /// has to narrow — the heading stays, everything under it goes.
    sidebar_root: GBox,
    /// The list and its note: the part that folds away. Held apart from the
    /// heading so collapsing is one `set_visible` rather than a walk over
    /// children, and so the heading can never accidentally go with it.
    sidebar_body: GBox,
    /// The disclosure control. Its arrow and its tooltip are the only things
    /// that say which way the fold goes, so both are rewritten on every change
    /// rather than set once.
    sidebar_toggle: Button,
    /// The word "BOOKMARKS". Held because GTK CSS cannot hide a widget —
    /// there is no `display: none`, and `opacity: 0` still occupies its
    /// width — so the heading has to be hidden from here or a folded sidebar
    /// keeps a hundred pixels of chrome open to say what is not in it.
    sidebar_title: Label,
    /// The row this window is sitting on, so navigating can be remembered
    /// against it. `None` when the user arrived somewhere unsaved.
    active_bookmark: Cell<Option<usize>>,

    queue: RefCell<Option<QueueClient>>,
    /// Stop watching even if the daemon is idle when a screen closes.
    subscriptions: RefCell<Vec<glib::JoinHandle<()>>>,
    /// The same daemon again, for the operations that change what is *on* a
    /// machine rather than moving bytes between two. `None` until it answers,
    /// and the actions say so rather than failing silently — the window can
    /// browse without a daemon and has always been able to.
    files: RefCell<Option<crate::files::FilesClient>>,
    queue_list: ListBox,
    /// The other list this panel can show. Same space, different question.
    history_list: ListBox,
    history: RefCell<Option<crate::history::HistoryClient>>,
    /// The operation each history row refers to, `None` where the row offers no
    /// undo — so Enter on an un-undoable row does nothing rather than something.
    history_ids: RefCell<Vec<Option<u64>>>,
    history_operations: RefCell<Vec<owlery_daemon::service::OperationView>>,
    history_reading: Cell<bool>,
    history_again: Cell<bool>,
    history_focus: Cell<bool>,
    /// Which of the two lists is on screen.
    showing_history: Cell<bool>,
    history_toggle: Button,
    /// The scroller both lists live in, so switching is a `set_child`.
    panel_scroller: ScrolledWindow,
    /// The job each visible queue row belongs to, indexed like the list.
    queue_ids: RefCell<Vec<u64>>,
    queue_summary: Label,
    /// The measured speed, kept out of `queue_summary` so it can sit right of it
    /// in monospace like the design draws it — and so a number that changes four
    /// times a second is not rewriting the sentence next to it.
    queue_throughput: Label,
    clear_button: Button,
    cancel_all_button: Button,
    /// "Cancel all" is armed by the first press and fires on the second.
    ///
    /// Not a modal: a dialog for something this cheap is a dialog people learn
    /// to dismiss without reading. Not nothing either — one press wiping out
    /// four hundred queued transfers with no chance to notice is the kind of
    /// thing you only forgive once. Disarmed by any queue change, so the
    /// confirmation always refers to the queue that is on screen.
    cancel_armed: Cell<bool>,

    /// One status line for the window rather than one per pane: everything it
    /// reports is about a thing the user just did, and they were only doing one.
    status: Label,
    error: Label,
    /// What the last finished run of the queue came to.
    ///
    /// Its own label rather than a colour swapped onto `status`: twenty-odd
    /// places write that line, none of them would think to take a danger class
    /// back off, and a leaked one paints "12 items in /srv" as a failure. This
    /// one is written from exactly one place and nothing else can disturb it.
    run_report: Label,

    /// The strip of key hints along the bottom, and which list the keyboard is
    /// in — the two halves of one answer, because the hints are only right
    /// relative to where a press would land (`hints_view` says why).
    ///
    /// `None` is the keyboard being somewhere that is not one of the four
    /// lists, which is an ordinary state: focus lands on toolbar buttons.
    hint_bar: GBox,
    hint_scope: Cell<Option<keymap::Scope>>,

    /// The last thing the daemon said the queue was, so the panel can be drawn
    /// again without waiting for it to say something new — a preference that
    /// changes how a row looks must not sit unapplied until the next transfer.
    queue_jobs: RefCell<Vec<JobView>>,
    /// The widgets of each drawn queue row, so a progress tick can write into
    /// them instead of replacing them. Parallel to `queue_shape`.
    queue_cells: RefCell<Vec<JobCells>>,
    /// What about each queue row decides its *widgets* rather than their text.
    /// While this is unchanged the rows are updated in place; when it changes
    /// they are rebuilt. See `render_queue`.
    queue_shape: RefCell<Vec<JobShape>>,
    /// How many jobs are unfinished, for the cancel-all confirmation's wording.
    queue_pending: Cell<usize>,
    /// What the queue panel's two buttons should show when the queue is on
    /// screen. Remembered so switching back from History restores them.
    queue_clearable: Cell<bool>,
    queue_has_pending: Cell<bool>,
    /// The state of each visible queue row, indexed like the list, so a key
    /// press knows what it is allowed to mean.
    queue_states: RefCell<Vec<queue_view::State>>,
    /// The local pane's whole column, so single-pane mode can hide it.
    ///
    /// Hidden, not destroyed: the pane keeps its directory, and F5 still means
    /// "send this to the other pane's directory". A single-pane mode that threw
    /// the local side away would have to invent a destination, and the honest
    /// destination is the one the user last chose.
    local_pane_widget: RefCell<Option<GBox>>,
    /// The two pane-mode toggles, so a shortcut can flip the button rather
    /// than the flag behind it.
    sync_button: gtk4::ToggleButton,
    compare_button: gtk4::ToggleButton,
    /// The user's shortcuts, resolved once from the settings.
    ///
    /// Held rather than rebuilt per keystroke: `from_overrides` runs the whole
    /// conflict check, which is the right amount of work when the file changes
    /// and far too much on every key.
    keymap: RefCell<keymap::Keymap>,
    /// Whether the two panes move together.
    sync_browsing: Cell<bool>,
    /// Whether rows carry a comparison mark.
    compare_marks: Cell<bool>,
    /// The most recent user move in either pane is the one allowed to
    /// lead synchronised browsing. A delayed reply cannot undo a newer step.
    last_move: Cell<u64>,
    /// Jobs we have already reacted to finishing. The daemon re-sends the whole
    /// queue on every change, so without this a completed job would re-list its
    /// pane on every later progress tick of every other job.
    settled: RefCell<HashSet<u64>>,
    /// The bar offering to send whatever `inbox` is holding to the remote
    /// pane's folder. Hidden when nothing is waiting.
    inbox_bar: GBox,
    /// The bar naming what this host has open in an editor, and offering to
    /// stop. Hidden when nothing is.
    edit_bar: GBox,
    /// The closure the inbox calls when it changes; held here because the
    /// inbox holds it weakly, so it lives exactly as long as this window.
    inbox_watch: RefCell<Option<Rc<dyn Fn()>>>,
    /// The daemon again, for files open in an editor. `None` until it answers,
    /// like the other three.
    edits: RefCell<Option<crate::edit::EditClient>>,
    /// Sessions this window asked for, and only those.
    ///
    /// The daemon's list is every session on the machine, so "launch an editor
    /// for anything that is ready" is wrong in two ways at once: a second tab
    /// opens a second editor on the same working copy, and a tab on `staging`
    /// opens one on a file being edited on `prod`. Two editors writing one file
    /// is not cosmetic — both save to the same path, and the poll loop ships
    /// whichever version happened to land.
    ///
    /// So the rule is the simple one: **the window that asked is the window
    /// that opens it.** Filtering by host would not be enough, because two tabs
    /// on one host are still two windows.
    editors_asked: RefCell<HashSet<u64>>,
    /// The daemon's last word on what is open in an editor.
    ///
    /// Held because a key press has no listing to hand: the bar is redrawn from
    /// a signal, and Ctrl+Shift+E arrives between two of them. Kept as the
    /// wire type rather than a digest of it, so the one place that decides
    /// *which* session an action is about — `edit_view::banner` — is asked the
    /// same question by the button and by the key.
    open_edits: RefCell<Vec<crate::edit_view::Open>>,
    /// Of those, the ones an editor has already been launched for.
    ///
    /// A session sits in `ready` for as long as somebody is typing, so without
    /// this every change to every other session would launch another copy.
    editors_opened: RefCell<HashSet<u64>>,
    /// Whether the current run has already been reported.
    ///
    /// Starts **true**, so opening the window onto a queue that drained in some
    /// earlier session says nothing: the report is about a run the user just
    /// watched, and announcing one they were not here for reads as something
    /// having just happened. Cleared the moment anything is pending again, which
    /// is what makes a second batch get its own report.
    run_reported: Cell<bool>,
}

/// Open the dual-pane browser on a connected session, in `tab`.
pub fn present(
    tab: &Rc<Tab>,
    session: Session,
    host: &str,
    config_file: Option<PathBuf>,
    remote_path: String,
    remote_entries: &[Entry],
    start: &crate::window::Start,
) {
    let window = tab.window();
    // A workspace, not a decision: unlike the host-key card this one resizes,
    // which `Chrome::Workspace` tells the tab strip below.
    // It needs room the host-key card did not: two file panes side by side
    // plus the sidebar. `set_default_size` is no use here — the window is
    // already mapped at the card's size and a default only applies to one that
    // has never been shown — so this is a floor, which a mapped window does
    // grow to meet. Without it the panes come out ~245px each and every
    // filename ellipsizes to nothing: a dual-pane browser you cannot read.
    // A floor for one frame, then released — and the release is the point.
    //
    // `set_size_request` on the window is how this screen grows out of the
    // host-key card's size, because `set_default_size` does nothing to a window
    // that is already mapped. Left in place it is also a permanent floor in
    // `WM_NORMAL_HINTS`, which is a window manager's instruction never to tile
    // this window smaller — so the window could not be snapped to half a
    // screen, and dragging it to a side edge silently did nothing while
    // dragging to the top still maximised. Reported from use as "it doesn't
    // snap like other programs".
    //
    // Requesting the size and dropping the request on the next idle keeps the
    // growth and gives up the floor: the window is already this big by then, so
    // nothing moves, and what it reports as its *minimum* falls back to what the
    // widgets actually need.
    //
    // The size is last time's, the first time a browser opens in a run, and
    // `window_size` says why it is size and never position.
    crate::window_size::grow_to_browser(&window);
    tab.set_place(Place::at(host, &remote_path));

    let rt = session.rt.clone();
    let session_handle = session.clone();
    let browser = Rc::new(Browser {
        rt: rt.clone(),
        window: window.clone(),
        tab: Rc::downgrade(tab),
        tab_id: tab.id(),
        host: host.to_owned(),
        config_file,
        session: session_handle,
        local: Rc::new(new_pane(Side::Local, Box::new(LocalFs::new(rt)))),
        remote: Rc::new(new_pane(Side::Remote, Box::new(session))),
        bookmarks: RefCell::new(Bookmarks::default()),
        bookmark_list: ListBox::new(),
        bookmark_rows: RefCell::new(Vec::new()),
        bookmark_filter: RefCell::new(String::new()),
        bookmark_filter_label: text("", &["pane-filter"]),
        bookmark_note: text("", &["footnote"]),
        sidebar_root: shell(&["sidebar"]),
        sidebar_body: shell(&["sidebar-body"]),
        sidebar_toggle: Button::new(),
        sidebar_title: text("BOOKMARKS", &["section-label"]),
        active_bookmark: Cell::new(None),
        queue: RefCell::new(None),
        subscriptions: RefCell::new(Vec::new()),
        files: RefCell::new(None),
        queue_list: ListBox::new(),
        queue_ids: RefCell::new(Vec::new()),
        history_list: ListBox::new(),
        history: RefCell::new(None),
        history_ids: RefCell::new(Vec::new()),
        history_operations: RefCell::new(Vec::new()),
        history_reading: Cell::new(false),
        history_again: Cell::new(false),
        history_focus: Cell::new(false),
        showing_history: Cell::new(false),
        history_toggle: Button::with_label("History"),
        panel_scroller: ScrolledWindow::new(),
        queue_summary: text("Connecting to the transfer daemon…", &["footnote"]),
        queue_throughput: text("", &["footnote", "throughput"]),
        clear_button: Button::with_label("Clear finished"),
        cancel_all_button: Button::with_label("Cancel all"),
        queue_jobs: RefCell::new(Vec::new()),
        queue_cells: RefCell::new(Vec::new()),
        queue_shape: RefCell::new(Vec::new()),
        cancel_armed: Cell::new(false),
        status: text("", &["footnote"]),
        run_report: text("", &["footnote"]),
        error: text("", &["error"]),
        settled: RefCell::new(HashSet::new()),
        hint_bar: shell(&["hint-bar"]),
        hint_scope: Cell::new(Some(keymap::Scope::Pane)),
        queue_pending: Cell::new(0),
        queue_clearable: Cell::new(false),
        queue_has_pending: Cell::new(false),
        queue_states: RefCell::new(Vec::new()),
        edits: RefCell::new(None),
        open_edits: RefCell::new(Vec::new()),
        editors_asked: RefCell::new(HashSet::new()),
        editors_opened: RefCell::new(HashSet::new()),
        run_reported: Cell::new(true),
        sync_button: gtk4::ToggleButton::new(),
        compare_button: gtk4::ToggleButton::new(),
        keymap: RefCell::new(load_keymap()),
        local_pane_widget: RefCell::new(None),
        sync_browsing: Cell::new(false),
        compare_marks: Cell::new(false),
        last_move: Cell::new(0),
        inbox_bar: shell(&["inbox-bar"]),
        edit_bar: shell(&["inbox-bar"]),
        inbox_watch: RefCell::new(None),
    });
    *browser.local.browser.borrow_mut() = Rc::downgrade(&browser);
    *browser.remote.browser.borrow_mut() = Rc::downgrade(&browser);

    let card = shell(&["card"]);
    // Window actions belong to the whole browser. A toolbar, the
    // bookmark list and both halves of the queue/history panel must
    // honour the same bindings as a file pane.
    let workspace_keys = gtk4::EventControllerKey::new();
    workspace_keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let weak = Rc::downgrade(&browser);
    workspace_keys.connect_key_pressed(move |_, key, _, state| {
        let Some(browser) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let action = browser
            .keymap
            .borrow()
            .pressed(keymap::Scope::Window, key, state);
        match action {
            Some(keymap::Action::Automations) => show_automations(&browser),
            Some(keymap::Action::RemoteCopy) => show_remote_copy(&browser),
            Some(keymap::Action::AgentBridge) => {
                crate::agent_bridge::present(&browser.window(), &browser.rt)
            }
            Some(keymap::Action::AgentReview) => {
                crate::agent_review::present(&browser.window(), &browser.rt)
            }
            Some(keymap::Action::ReloadEditing) => reload_editing(&browser),
            Some(keymap::Action::StopEditing) => stop_editing(&browser),
            Some(keymap::Action::ConnectElsewhere) => back_to_sheet(&browser.local),
            Some(keymap::Action::OpenSettings) => {
                crate::settings::present(&browser.window(), &browser.rt)
            }
            Some(keymap::Action::TogglePanel) => browser.history_toggle.emit_clicked(),
            Some(keymap::Action::ToggleBookmarks) => toggle_bookmarks(&browser),
            Some(
                mode @ (keymap::Action::ToggleSyncBrowsing | keymap::Action::ToggleComparison),
            ) => {
                toggle_pair_mode(&browser, mode);
            }
            // Lists own focus and filtering. Tabs owns the strip.
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    card.add_controller(workspace_keys);

    let main = shell(&["main"]);
    main.set_orientation(Orientation::Horizontal);
    main.set_vexpand(true);
    main.append(&sidebar(&browser));

    let panes = shell(&["panes"]);
    panes.set_orientation(Orientation::Horizontal);
    panes.set_vexpand(true);
    // Exactly half each, always. Without this the wider header wins: typing a
    // filter into one pane visibly stole width from the other, which is the
    // "peers" invariant failing in the most literal way available.
    //
    // Which is also why the divider is a CSS border on the second pane and not
    // a `Separator` widget — `homogeneous` gives *every* child the same width,
    // so a separator between them took a third of the window.
    panes.set_homogeneous(true);
    panes.set_hexpand(true);
    let local_widget = pane_widget(&browser.local, &browser.host);
    panes.append(&local_widget);
    panes.append(&pane_widget(&browser.remote, &browser.host));
    *browser.local_pane_widget.borrow_mut() = Some(local_widget);
    apply_layout(&browser);
    main.append(&panes);
    // Keep the connection gate's encryption fact visible throughout the session.
    if let Some(line) = crate::hostkey_view::session_warning(host) {
        let banner = text(&line, &["plaintext-banner"]);
        banner.set_wrap(false);
        banner.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        banner.set_tooltip_text(Some(&line));
        card.append(&banner);
    }
    // The panes and everything that sits directly under them go in the top half
    // of a draggable split; the queue panel is the bottom half.
    let upper = shell(&[]);
    upper.set_orientation(Orientation::Vertical);
    upper.set_vexpand(true);
    upper.append(&main);
    // Between the panes and the queue: the files handed in from outside, and
    // the one button that sends them. Drawn from the inbox whenever it or the
    // remote folder changes, hidden otherwise.
    browser.inbox_bar.set_orientation(Orientation::Horizontal);
    browser.inbox_bar.set_spacing(10);
    browser.inbox_bar.set_visible(false);
    upper.append(&browser.inbox_bar);
    // The same class: it is the same kind of thing — a strip across the bottom
    // that is there only while something is true, saying what and offering the
    // one action about it. A second style would be a second thing to keep in
    // step, for no difference anybody could name.
    browser.edit_bar.set_orientation(Orientation::Horizontal);
    browser.edit_bar.set_spacing(10);
    browser.edit_bar.set_visible(false);
    upper.append(&browser.edit_bar);
    draw_inbox_bar(&browser);
    {
        let weak = Rc::downgrade(&browser);
        let watch: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(b) = weak.upgrade() {
                draw_inbox_bar(&b);
            }
        });
        crate::inbox::watch(&watch);
        *browser.inbox_watch.borrow_mut() = Some(watch);
    }
    // **The split is draggable, and that is what lets the queue be small
    // without being squeezed.** `queue_panel`'s scroller carries a minimum with
    // a comment saying why — "without the minimum the panes' own minimum
    // squeezes the queue down to one clipped row, which hides the failure
    // underneath the transfer you were watching". That reasoning is about the
    // *layout* deciding, and it is the reason the minimum could not simply be
    // lowered to make the window tile. A handle moves the decision to the
    // person: the floor stays low enough for a 540 px window to exist, and
    // anyone who wants six job rows drags for them and keeps them.
    //
    // `resize_start_child` and not the end: growing the window should give the
    // listings the new room, because a queue that grew every time the window
    // did would end up owning half the screen for three rows. Neither child may
    // shrink below its own minimum — so the queue can never be dragged to
    // nothing, which is a recurring complaint about
    // clients that hide it.
    let split = gtk4::Paned::new(Orientation::Vertical);
    split.set_start_child(Some(&upper));
    split.set_end_child(Some(&queue_panel(&browser)));
    split.set_resize_start_child(true);
    split.set_resize_end_child(false);
    split.set_shrink_start_child(false);
    split.set_shrink_end_child(false);
    split.set_vexpand(true);
    split.add_css_class("workspace-split");
    card.append(&split);
    restore_queue_height(&split);

    let footer = shell(&["footer"]);
    footer.set_orientation(Orientation::Horizontal);
    footer.set_spacing(12);
    browser.status.set_hexpand(true);
    // One line, shortened rather than reflowed — the same rule `run_report`
    // below already follows, and for a second reason that only shows up when
    // the window is tiled. `text()` wraps by default, and a wrapping label's
    // *minimum* width is its longest unbreakable word. This label is set to
    // paths ("Opening /srv/www/releases/2026-09-18-hotfix/…") and to daemon
    // error strings, neither of which contain spaces — so without this the
    // window's stated minimum grew when you walked into a deep folder, and a
    // window already tiled to half a screen would be pushed wider by the
    // window manager and lose its tile. Measured: the same window reported a
    // 1000 px minimum in a shallow directory and 1260 in a deep one.
    browser.status.set_wrap(false);
    browser
        .status
        .set_ellipsize(gtk4::pango::EllipsizeMode::End);
    footer.append(&browser.status);
    browser.run_report.set_visible(false);
    // One line, and shortened rather than reflowed if the window is narrow: a
    // footer that grows a second line when a run ends moves everything above it
    // at exactly the moment the user is reading something else.
    browser.run_report.set_wrap(false);
    browser
        .run_report
        .set_ellipsize(gtk4::pango::EllipsizeMode::End);
    footer.append(&browser.run_report);
    footer.append(&browser.error);
    card.append(&footer);

    // Below everything, including the status line: it is the one strip that is
    // never about what just happened, so it must never be where the eye goes
    // to find out.
    browser.hint_bar.set_orientation(Orientation::Horizontal);
    browser.hint_bar.set_spacing(16);
    card.append(&browser.hint_bar);
    // The four lists a shortcut can be pressed in, each telling the bar when
    // the keyboard arrives. Registered together rather than beside each list's
    // own construction so that a fifth list cannot be added without this line
    // being the obvious place it is missing from.
    watch_focus(
        &browser,
        browser.local.list.upcast_ref(),
        keymap::Scope::Pane,
    );
    watch_focus(
        &browser,
        browser.remote.list.upcast_ref(),
        keymap::Scope::Pane,
    );
    watch_focus(
        &browser,
        browser.bookmark_list.upcast_ref(),
        keymap::Scope::Bookmarks,
    );
    watch_focus(
        &browser,
        browser.queue_list.upcast_ref(),
        keymap::Scope::Panel,
    );
    watch_focus(
        &browser,
        browser.history_list.upcast_ref(),
        keymap::Scope::Panel,
    );
    for list in [&browser.queue_list, &browser.history_list] {
        list.connect_row_selected(glib::clone!(
            #[weak(rename_to = b)]
            browser,
            move |_, _| {
                if b.hint_scope.get() == Some(keymap::Scope::Panel) {
                    draw_hints(&b);
                }
            }
        ));
    }
    draw_hints(&browser);

    tab.show(&card, Chrome::Workspace);
    // Closing the tab closes the session. Only the session: the queue belongs
    // to the daemon, so a transfer in flight to this host carries on.
    // The tab owns this browser until the screen changes. Widget callbacks
    // and the drop registry only borrow it. Even when an approved operation
    // outlives the screen, its rows and its drag targets are retired now.
    LIVE.with(|l| l.borrow_mut().push(Rc::downgrade(&browser)));
    let closing = Rc::clone(&browser);
    tab.on_close(move || {
        let old = Rc::downgrade(&closing);
        LIVE.with(|l| l.borrow_mut().retain(|w| !w.ptr_eq(&old)));
        for pane in [&closing.local, &closing.remote] {
            *pane.browser.borrow_mut() = Weak::new();
            stop_measuring(pane);
        }
        for subscription in closing.subscriptions.borrow_mut().drain(..) {
            subscription.abort();
        }
        closing.session.clone().close();
    });
    // Something dropped on this tab's button in the strip goes to this
    // session's remote folder — the decisions are `drag::onto_tab`'s. Set
    // after `show`, like `on_close`: `show` clears every hook the previous
    // screen left, so a hook registered before it is gone before the first
    // drop. That is how this one shipped dead — every unit test passed, and
    // only a real pointer found it.
    {
        let weak = Rc::downgrade(&browser);
        tab.on_drop(move |dropped| weak.upgrade().is_some_and(|b| dropped_on_tab(&b, dropped)));
    }

    load_bookmarks(&browser);
    // If this host and folder are already saved, the window is sitting on that
    // row — so navigating from here updates it, which is what makes a bookmark
    // a place you return to rather than a place you once were. Matched rather
    // than passed in, because the trip through the host-key check and the
    // credential prompt has nowhere to carry a bookmark identity, and matching
    // gets it right for a plain command-line launch too.
    let arrived_at = browser
        .bookmarks
        .borrow()
        .items()
        .iter()
        .position(|b| b.host == browser.host && b.remote == remote_path);
    browser.active_bookmark.set(arrived_at);
    draw_bookmarks(&browser);

    render(&browser.remote, &remote_path, remote_entries, false);
    // The local side has nothing to hand us, so it navigates like any other
    // move — which also means a home directory that cannot be read reports
    // itself through the same path as any other failure.
    navigate(
        &browser.local,
        start
            .local
            .clone()
            .unwrap_or_else(|| local::start_dir().to_string_lossy().into_owned()),
        Navigation::Load,
    );
    attach_daemon(&browser);
}

fn new_pane(side: Side, source: Box<dyn Browsable>) -> Pane {
    let list = ListBox::new();
    // Multiple, so F5 can move more than one thing. Ctrl-click adds, Shift-click
    // and Shift-arrows extend — GTK's own conventions, which is the point: this
    // is a list, and it should behave like every other list the user has met.
    list.set_selection_mode(SelectionMode::Multiple);
    list.add_css_class("filelist");
    // Keep the label visible: an icon or a `..` row alone assumes the user
    // already knows how to leave a directory.
    let up = Button::new();
    let up_label = GBox::new(Orientation::Horizontal, 4);
    up_label.append(&Image::from_icon_name("go-up-symbolic"));
    up_label.append(&Label::new(Some("Up")));
    up.set_child(Some(&up_label));
    up.add_css_class("small");
    up.add_css_class("pane-up");
    // Not a Tab stop, for the sidebar fold's reason: Tab belongs to the
    // four-stop cycle. A focusable Up was where Shift+Tab landed whenever the
    // keyboard was not already in a list, and the name typed next and the F5
    // after it went nowhere (`tabs.sh`, 2026-10-31). Backspace is the key.
    up.set_focusable(false);
    up.set_valign(Align::Center);
    up.set_sensitive(false);
    Pane {
        side,
        source,
        arrived: Cell::new(false),
        path: RefCell::new(String::new()),
        folder_id: Cell::new(0),
        all: RefCell::new(Vec::new()),
        rows: RefCell::new(Vec::new()),
        typed: RefCell::new(String::new()),
        typed_label: text("", &["pane-filter"]),
        typed_at: Cell::new(None),
        list,
        header_path: text("", &["pane-path"]),
        entries: RefCell::new(Vec::new()),
        up,
        crumbs: shell(&["pane-crumbs"]),
        history: RefCell::new(crate::path_bar::History::default()),
        home: RefCell::new(None),
        browser: RefCell::new(Weak::new()),
        listings: RefCell::default(),
        measured: RefCell::new(BTreeMap::new()),
        measuring: RefCell::new(None),
    }
}

fn pane_widget(pane: &Rc<Pane>, host: &str) -> GBox {
    let column = shell(&["pane"]);
    column.set_hexpand(true);

    let head = shell(&["pane-header"]);
    head.set_orientation(Orientation::Horizontal);
    head.set_spacing(5);
    let badge = text(pane.side.badge(), &["badge"]);
    badge.set_valign(Align::Center);
    head.append(&badge);
    if pane.side == Side::Remote {
        // The host name is the button that changes the host. No new chrome for
        // it: the thing you would click to change a value is the value.
        let name = text(&crate::connect_view::shown_host(host), &["pane-host"]);
        name.set_valign(Align::Center);
        // No wrapping: the header is one line, and a long alias that took a
        // second line pushed the path and the copy button out of alignment with
        // the other pane — which is the one thing these two headers must not do.
        name.set_wrap(false);
        name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        name.set_max_width_chars(18);
        // A floor as well as a ceiling. The crumb bar's natural width is the
        // whole path, so it wins every negotiation for the header's space and
        // squeezed the host name down to "…" — which removes the one thing that
        // says *which server* the pane on the right is showing, on the screen
        // where that matters most. Eight characters is enough to tell two
        // hosts apart; the tooltip and the crumbs carry the rest.
        name.set_width_chars(8);

        let switch = Button::new();
        switch.set_child(Some(&name));
        switch.add_css_class("host-button");
        switch.set_valign(Align::Center);
        if let Some(browser) = pane.browser.borrow().upgrade() {
            switch.set_tooltip_text(Some(&shortcut_hint(
                &browser,
                keymap::Action::ConnectElsewhere,
                "Connect to a different host",
            )));
        }
        switch.connect_clicked(glib::clone!(
            #[weak(rename_to = p)]
            pane,
            move |_| back_to_sheet(&p)
        ));
        head.append(&switch);
    }
    // Ellipsised at the START: the tail of a deep path is what identifies it,
    // and this is the line a user checks before doing something irreversible.
    pane.header_path.set_valign(Align::Center);
    pane.header_path.set_hexpand(true);
    pane.header_path.set_wrap(false);
    pane.header_path
        .set_ellipsize(gtk4::pango::EllipsizeMode::Start);
    pane.header_path.set_selectable(true);
    pane.header_path.set_focusable(false);
    pane.typed_label.set_valign(Align::Center);
    pane.typed_label.set_visible(false);
    pane.typed_label.set_wrap(false);
    pane.typed_label
        .set_ellipsize(gtk4::pango::EllipsizeMode::End);
    pane.typed_label.set_max_width_chars(12);
    head.append(&pane.typed_label);

    // The crumbs replace the path label rather than sitting beside it: two
    // renderings of the same path, one clickable and one not, is two things
    // that can disagree about where the pane is. The full path survives as the
    // tooltip, because it is the line a user checks before doing something
    // irreversible and it must still be readable in one piece.
    let p = Rc::downgrade(pane);
    pane.up.connect_clicked(move |_| {
        if let Some(pane) = p.upgrade() {
            go_up(&pane, Navigation::FromHeader);
        }
    });
    head.append(&pane.up);
    pane.crumbs.set_orientation(Orientation::Horizontal);
    pane.crumbs.set_valign(Align::Center);
    pane.crumbs.set_hexpand(true);
    // The crumbs go in a scroller that never shows a scrollbar, and that is a
    // width decision rather than a scrolling one. A row of buttons reports the
    // sum of their minimums as its own, so the path bar set a floor under the
    // pane — and `panes.set_homogeneous(true)` charges the widest pane's floor
    // twice, which put ~230 px of *window* minimum in the two headers and was
    // what stopped the window tiling to half a screen. Inside a scroller with
    // `min_content_width(0)` the crumbs ask for nothing and take what is left.
    //
    // The path is the right thing to make yield. It is already the variable-
    // width part of the header — that is what elision is for — while the badge
    // says which side this is and the host button says which server, and
    // `browser.rs`'s own comment on that button calls it "the one thing that
    // says which server the pane on the right is showing, on the screen where
    // that matters most". Those two do not yield; the path does.
    let crumb_scroller = ScrolledWindow::new();
    crumb_scroller.set_policy(PolicyType::External, PolicyType::Never);
    crumb_scroller.set_min_content_width(0);
    crumb_scroller.set_hexpand(true);
    crumb_scroller.set_child(Some(&pane.crumbs));
    head.append(&crumb_scroller);

    // Where this pane has been. A menu rather than a back button: the panes do
    // not have browser semantics — there is no forward, and "back" after a
    // transfer means something the user did not ask about.
    let recent = gtk4::MenuButton::new();
    recent.set_icon_name("document-open-recent-symbolic");
    recent.add_css_class("small");
    recent.set_valign(Align::Center);
    crate::window::describe_icon(&recent, "Places this pane has been");
    // Built when it is opened, not when the header is: the list changes every
    // time the pane moves, and a popover assembled once shows where the pane
    // was when the window opened.
    recent.set_create_popup_func(glib::clone!(
        #[weak(rename_to = p)]
        pane,
        move |button| {
            button.set_popover(Some(&history_popover(&p)));
        }
    ));
    head.append(&recent);

    // A button as well as Ctrl+G, because a keyboard shortcut nobody is told
    // about is a feature only its author has.
    let goto = Button::from_icon_name("edit-find-symbolic");
    goto.add_css_class("small");
    goto.set_valign(Align::Center);
    if let Some(browser) = pane.browser.borrow().upgrade() {
        crate::window::describe_icon(
            &goto,
            &shortcut_hint(&browser, keymap::Action::GoToFolder, "Go to folder"),
        );
    }
    goto.connect_clicked(glib::clone!(
        #[weak(rename_to = p)]
        pane,
        move |_| go_to_folder(&p)
    ));
    head.append(&goto);

    // A button as well as the key, because F5 is invisible. It points at the
    // other pane, which is the whole statement: this goes over there.
    let copy = Button::from_icon_name(match pane.side {
        Side::Local => "go-next-symbolic",
        Side::Remote => "go-previous-symbolic",
    });
    copy.add_css_class("small");
    copy.set_valign(Align::Center);
    crate::window::describe_icon(&copy, "Copy the selection to the other pane (F5)");
    copy.connect_clicked(glib::clone!(
        #[weak(rename_to = p)]
        pane,
        move |_| copy_selection(&p)
    ));
    head.append(&copy);

    column.append(&head);

    column.append(&column_heads());

    let scroller = ScrolledWindow::new();
    scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
    scroller.set_vexpand(true);
    // A minimum on the contents rather than `set_default_size` on the window:
    // the window is already mapped at the host-key card's size by now, and a
    // default size only applies to a window that has never been shown.
    // 180, not the 330 this used to be. The old number was two-thirds of the
    // height a quarter-screen window has in total, so it alone made tiling to
    // one impossible. It is a floor for how few files are worth showing, and
    // six rows is thin but is still a list; below that the pane stops being one.
    scroller.set_min_content_height(180);
    // Deliberately absent: a `set_min_content_width` here does nothing at all,
    // because the horizontal policy above is `Never` and GTK only consults
    // min-content-width when a horizontal scrollbar may appear. This line used
    // to ask for 430 and three of this repo's own documents blamed those 430s —
    // 860 px across two panes — for the window's refusal to tile. Measured:
    // setting it to 0 moved the window's minimum by exactly nothing. The width
    // was in the pane headers. Left here as a comment so the wrong answer is
    // not rediscovered and believed a second time.
    scroller.set_child(Some(&pane.list));
    column.append(&scroller);

    deliberate_activation(&pane.list);
    pane.list.connect_row_activated(glib::clone!(
        #[weak(rename_to = p)]
        pane,
        move |_, row| activate(&p, row.index())
    ));

    install_context_menu(pane);
    install_drag_and_drop(pane);

    // Tab switches panes.
    //
    // Taken over from GTK's default focus chain deliberately. Left to itself,
    // Tab walks out of the list into the panel's buttons and Shift+Tab does not
    // come back — there was simply no way to reach the other pane from the
    // keyboard, in an app whose stated defaults are dual-pane and keyboard-first.
    // Every dual-pane file manager binds Tab to this
    // and users arrive expecting it.
    let keys = gtk4::EventControllerKey::new();
    keys.connect_key_pressed(glib::clone!(
        #[weak(rename_to = p)]
        pane,
        #[upgrade_or]
        gtk4::glib::Propagation::Proceed,
        move |_, key, _, state| {
            // Ctrl-Tab and friends stay GTK's, so nothing that a user expects to
            // move between tabs or windows is swallowed here.
            let mods = Mods::of(state);
            let (plain, shift) = (mods.plain(), mods.shift);
            // Tab owns the whole cycle: local pane -> remote pane -> queue -> local.
            //
            // Leaving Shift+Tab to GTK was tried first and does not work — focus
            // never left the list, so eight presses of "back then space" silently
            // enqueued eight duplicate transfers instead of reaching a button.
            // Owning both directions is the only way the window is navigable, and
            // it makes the cycle something that can be described in one line.
            if plain && matches!(key, gtk4::gdk::Key::Tab | gtk4::gdk::Key::ISO_Left_Tab) {
                if let Some(browser) = p.browser.borrow().upgrade() {
                    step(&browser, Stop::Pane(p.side), !shift);
                }
                return glib::Propagation::Stop;
            }
            // Everything rebindable goes through the keymap. The literals that
            // used to be here were the defaults *and* the dispatch, so a user's
            // shortcut could only have been a second `if` that disagreed with the
            // first — `keymap::Action::default_binding` now holds the defaults and
            // this holds only what each action does.
            //
            // Above the typing filter, and that ordering is load-bearing: a
            // printable key with no Ctrl or Alt is a letter of a filename, which is
            // why `keymap` refuses to bind one at all.
            let action = p
                .browser
                .borrow()
                .upgrade()
                .and_then(|b| b.keymap.borrow().pressed(keymap::Scope::Pane, key, state));
            if let Some(action) = action {
                match action {
                    keymap::Action::CopyToOtherPane => copy_selection(&p),
                    keymap::Action::MoveToOtherPane => move_selection(&p),
                    keymap::Action::DeleteSelection => delete_selection(&p),
                    keymap::Action::Rename => rename_selected(&p),
                    keymap::Action::NewFolder => new_folder(&p),
                    keymap::Action::GoToFolder => go_to_folder(&p),
                    keymap::Action::Refresh => navigate(&p, p.here(), Navigation::Load),
                    keymap::Action::MeasureSize => measure_selection(&p),
                    keymap::Action::EditInPlace => edit_selection(&p),
                    keymap::Action::SyncFolders => sync_folders(&p),
                    keymap::Action::BookmarkHere => bookmark_here(&p),
                    // Escape and Backspace are handled *here*, in the match, and
                    // that is not a style choice — it is the fix for a bug this
                    // handler shipped with.
                    //
                    // The `_` arm below used to carry a comment saying these were
                    // "fixed keys this handler never sees because they are matched
                    // above". That was true of Tab and of nothing else. `Keymap`
                    // binds Escape to `ClearFilter` and Backspace to `GoUp`, both
                    // window-scoped, so `pressed(Scope::Pane, …)` answered
                    // `Some(…)` for each — and fell straight through `_` to
                    // `Proceed`, returning before the blocks further down could
                    // run. Those blocks were unreachable code that read as if it
                    // worked. The effect on the window was that **once you typed a
                    // letter there was no way back**: Escape did not clear what you
                    // had typed and Backspace neither shortened it nor went up, so
                    // the only exit was to navigate away and come back. Reported
                    // from use, not found by a test, because every test called the
                    // functions directly instead of pressing the key.
                    keymap::Action::ClearFilter => {
                        // A running measurement first: Escape means "stop what you
                        // are doing", and the walk is the thing still doing
                        // something.
                        if !stop_measuring(&p) {
                            p.typed.borrow_mut().clear();
                            draw(&p);
                        }
                    }
                    keymap::Action::GoUp => {
                        // Shortens what has been typed, or — with nothing typed —
                        // goes up, which is what Backspace means in a file manager
                        // with an empty type-ahead.
                        let shortened = p.typed.borrow_mut().pop().is_some();
                        if shortened {
                            draw(&p);
                        } else {
                            go_up(&p, Navigation::Open);
                        }
                    }
                    // Scoped elsewhere.
                    _ => return glib::Propagation::Proceed,
                }
                return glib::Propagation::Stop;
            }
            // Typing jumps to a name. Not a search box you have to open first: in a
            // list of four hundred files the fastest thing a keyboard user can do
            // is start typing the name.
            //
            // It *selects* rather than filters, and that is a change made from use.
            // Filtering hid every other row, which meant a mistyped letter emptied
            // the pane and — with the bug above — stranded you there. Selecting
            // moves the highlight and leaves the directory on screen, so a wrong
            // letter is a wrong highlight rather than a wall. It is also what Nemo,
            // Explorer and Finder do, which is where the reflex comes from.
            if plain {
                if let Some(c) = key.to_unicode().filter(|c| !c.is_control()) {
                    // A pause means a new word. Without this the buffer accretes
                    // all session — type "Movies" now and "TV" a minute later and
                    // the pane hunts for "MoviesTV", which matches nothing and
                    // looks broken. Measured against the last keystroke rather than
                    // run off a timer: no timeout to fire into a dropped pane, and
                    // it is a plain comparison a test can make.
                    if p.typed_recently() {
                        p.typed.borrow_mut().push(c);
                    } else {
                        *p.typed.borrow_mut() = c.to_string();
                    }
                    p.typed_at.set(Some(std::time::Instant::now()));
                    draw(&p);
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        }
    ));
    pane.list.add_controller(keys);
    column
}

/// Close the session and return to the connect sheet.
///
/// The queue is untouched, and that is the point: transfers belong to the
/// daemon, so walking away from this host does not stop the files already in
/// flight to it. Only the *browsing* session closes.
fn back_to_sheet(pane: &Rc<Pane>) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    tracing::info!(host = %browser.host, "leaving for the connect sheet");
    let Some(tab) = browser.tab.upgrade() else {
        return;
    };
    crate::connect::present(
        &tab,
        browser.rt.clone(),
        browser.config_file.clone(),
        // Deliberately not carrying this session's directories back to the
        // sheet: the user is going there to pick a *different* host, where this
        // host's paths mean nothing.
        crate::window::Start::default(),
    );
}

/// Let a pane be dragged from and dropped onto.
///
/// Two kinds of drop are accepted and they mean different things:
///
/// - **From the other pane** — the same thing F5 does, said with the mouse.
///   A drop onto the pane the drag started from is ignored: "copy this to where
///   it already is" has no meaning, and doing nothing is better than a conflict
///   dialog asking whether to replace a file with itself.
/// - **From another application** — a file manager, a browser's download. Those
///   arrive as absolute local paths, so they only make sense dropped on the
///   *remote* pane, and only as an upload. Dropped on the local pane they are a
///   local file copy, which is not this program's job and which the file manager
///   the user just dragged from does better.
fn install_drag_and_drop(pane: &Rc<Pane>) {
    let source = gtk4::DragSource::new();
    source.set_actions(gtk4::gdk::DragAction::COPY);
    // What the icon says is decided where the payload is built, not read back
    // from the selection when the drag begins: by then GTK has handled the
    // button press on the row and the selection is no longer what was picked up.
    let carrying: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    let c = Rc::clone(&carrying);
    source.connect_prepare(glib::clone!(
        #[weak(rename_to = p)]
        pane,
        #[upgrade_or]
        None,
        move |_, _, _| {
            let names = selected_names(&p);
            if names.is_empty() {
                // Nothing selected: let the gesture fall through to the list, which
                // uses it for rubber-band selection.
                return None;
            }
            let side = match p.side {
                Side::Local => "local",
                Side::Remote => "remote",
            };
            *c.borrow_mut() = drag::summary(&names);
            // The tab goes with it, so a drop on another tab's button can find
            // the pane these names are relative to.
            let tab = p.browser.borrow().upgrade().map_or(0, |b| b.tab_id);
            let payload = drag::encode(side, tab, p.folder_id.get(), &names);
            Some(gtk4::gdk::ContentProvider::for_value(&payload.to_value()))
        }
    ));
    source.connect_drag_begin(move |_, drag| {
        // Left alone, GTK draws the payload, so the user watches the string
        // `owlery-selection:local` follow their pointer across the window.
        let label = gtk4::Label::new(Some(&carrying.borrow()));
        label.add_css_class("drag-icon");
        gtk4::DragIcon::for_drag(drag).set_child(Some(&label));
    });
    pane.list.add_controller(source);

    let target = gtk4::DropTarget::new(glib::Type::INVALID, gtk4::gdk::DragAction::COPY);
    target.set_types(&[gtk4::gdk::FileList::static_type(), String::static_type()]);
    target.connect_drop(glib::clone!(
        #[weak(rename_to = p)]
        pane,
        #[upgrade_or]
        false,
        move |target, value, _, _| {
            if let Ok(list) = value.get::<gtk4::gdk::FileList>() {
                return dropped_from_elsewhere(&p, &list);
            }
            if let Ok(text) = value.get::<String>() {
                if !internal_drag(target) {
                    return false;
                }
                return dropped_from_a_pane(&p, &text);
            }
            false
        }
    ));
    pane.list.add_controller(target);
}

/// A drop that came from the other pane.
/// A string prefix identifies the payload format. Only the source process
/// has a GdkDrag. Plain text from another app cannot select our local files.
pub(crate) fn internal_drag(target: &gtk4::DropTarget) -> bool {
    target.current_drop().and_then(|d| d.drag()).is_some()
}

fn dropped_from_a_pane(onto: &Rc<Pane>, payload: &str) -> bool {
    let Some(dragged) = drag::decode(payload) else {
        return false;
    };
    let Some(origin) = live().into_iter().find(|b| b.tab_id == dragged.tab) else {
        return false;
    };
    let Some(target) = onto.browser.borrow().upgrade() else {
        return false;
    };
    let source = if dragged.side == "local" {
        &origin.local
    } else {
        &origin.remote
    };
    if source.folder_id.get() != dragged.folder {
        target
            .status
            .set_text("The source folder changed. Select the files and drag them again.");
        return false;
    }
    match (dragged.side.as_str(), onto.side) {
        ("local", Side::Remote) => {
            // Both the queue client and the remote path belong to the
            // receiving tab. Only the local path comes from the source tab.
            copy_from(
                &target.local,
                origin.local.here(),
                dragged.names,
                Rc::clone(onto),
                false,
            );
        }
        ("remote", Side::Local) => {
            copy_from(
                &origin.remote,
                origin.remote.here(),
                dragged.names,
                Rc::clone(onto),
                false,
            );
        }
        _ => return false,
    }
    true
}

/// A drop that came from another application: absolute local paths.
fn dropped_from_elsewhere(onto: &Rc<Pane>, list: &gtk4::gdk::FileList) -> bool {
    let Some(browser) = onto.browser.borrow().upgrade() else {
        return false;
    };
    if onto.side == Side::Local {
        browser.status.set_text(
            "Dropped files can only go to the remote side — the local pane is already \
             on this computer.",
        );
        return false;
    }

    drop_files(&browser, list)
}

fn drop_files(browser: &Rc<Browser>, list: &gtk4::gdk::FileList) -> bool {
    let Some(paths) = list
        .files()
        .iter()
        .map(gio::File::path)
        .collect::<Option<Vec<_>>>()
    else {
        browser
            .status
            .set_text("Nothing sent. Drop files from a local folder or mounted drive.");
        return false;
    };
    send_local_paths(browser, &paths)
}

fn send_local_paths(browser: &Rc<Browser>, paths: &[PathBuf]) -> bool {
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let by_parent = drag::group_by_parent(&refs);
    if by_parent.is_empty() {
        browser.status.set_text("Nothing sent. Select local files with valid UTF-8 names outside Owlery’s temporary folders.");
        return false;
    }

    for (dir, names) in by_parent {
        copy_from(
            &browser.local,
            dir,
            names,
            Rc::clone(&browser.remote),
            false,
        );
    }
    true
}

/// The names selected in a pane, minus the way back up.
fn selected_names(pane: &Rc<Pane>) -> Vec<String> {
    pane.list
        .selected_rows()
        .iter()
        .filter_map(|row| usize::try_from(row.index()).ok())
        .filter_map(|i| pane.rows.borrow().get(i).cloned())
        .filter(|r| r.kind != Kind::Parent)
        .map(|r| r.name)
        .collect()
}

/// The three places the keyboard can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Bookmarks,
    Pane(Side),
    Queue,
}

/// The Tab cycle, in order, once.
///
/// Written down as a list rather than as a match arm per handler for the reason
/// `keys` exists: the four handlers each held their own copy of "what is next",
/// and four copies of an ordering is an ordering that disagrees with itself the
/// first time a stop is added — which is exactly what adding the sidebar would
/// have done.
const CYCLE: [Stop; 4] = [
    Stop::Bookmarks,
    Stop::Pane(Side::Local),
    Stop::Pane(Side::Remote),
    Stop::Queue,
];

/// Move one stop along the cycle, skipping any that have nothing on them.
///
/// Skipping matters: an empty queue or an empty sidebar that still took focus
/// would be a Tab press that appears to do nothing, and the user presses it
/// again rather than trusting it.
fn step(browser: &Rc<Browser>, from: Stop, forward: bool) {
    let n = CYCLE.len();
    let at = CYCLE.iter().position(|s| *s == from).unwrap_or(0);
    for hop in 1..=n {
        let next = if forward {
            (at + hop) % n
        } else {
            (at + n - hop % n) % n
        };
        if land(browser, CYCLE[next]) {
            return;
        }
    }
}

/// Put the keyboard on a stop. False when it has nothing to land on.
fn land(browser: &Rc<Browser>, stop: Stop) -> bool {
    match stop {
        Stop::Bookmarks => focus_bookmarks(browser),
        Stop::Pane(side) => focus_pane(browser, side),
        Stop::Queue => focus_queue_of(browser),
    }
}

/// The bookmark sidebar: the saved places, and the way back to them.
///
/// Flat, because folders came later and a flat list is the part
/// that is useful on its own.
///
/// It filters by typing rather than with a search box, which is what the design
/// draws. The panes already work that way, and one window that filters two
/// different ways depending on which third of it has focus is worse than either
/// convention on its own.
fn sidebar(browser: &Rc<Browser>) -> GBox {
    let side = browser.sidebar_root.clone();
    side.set_orientation(Orientation::Vertical);

    let head = shell(&["sidebar-head"]);
    head.set_orientation(Orientation::Horizontal);
    head.set_spacing(8);
    let title = browser.sidebar_title.clone();
    title.set_valign(Align::Center);
    title.set_hexpand(true);
    head.append(&title);
    browser.bookmark_filter_label.set_valign(Align::Center);
    browser.bookmark_filter_label.set_visible(false);
    browser.bookmark_filter_label.set_wrap(false);
    head.append(&browser.bookmark_filter_label);

    // The fold lives in the heading, which is the one row that survives it —
    // a control that disappears along with what it hides is a door that locks
    // behind you. `set_focusable(false)` for the reason the tab strip's
    // buttons are: Tab belongs to the four-stop cycle, and a button that
    // catches it adds a stop nobody asked for.
    browser.sidebar_toggle.add_css_class("sidebar-fold");
    browser.sidebar_toggle.set_focusable(false);
    browser.sidebar_toggle.set_valign(Align::Center);
    browser.sidebar_toggle.connect_clicked(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |_| {
            toggle_bookmarks(&b);
        }
    ));
    head.append(&browser.sidebar_toggle);
    side.append(&head);

    browser
        .bookmark_list
        .set_selection_mode(SelectionMode::Single);
    browser.bookmark_list.add_css_class("bookmark-rows");
    deliberate_activation(&browser.bookmark_list);
    browser.bookmark_list.connect_row_activated(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |_, row| {
            // Read out and released before acting: opening a bookmark redraws the
            // sidebar, which writes this very cell, and a borrow held across the
            // call is a panic rather than a wrong answer.
            let picked = b
                .bookmark_rows
                .borrow()
                .get(row.index().max(0) as usize)
                .copied()
                .flatten();
            if let Some(index) = picked {
                open_bookmark(&b, index);
            }
        }
    ));

    let scroller = ScrolledWindow::new();
    scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
    scroller.set_vexpand(true);
    scroller.set_child(Some(&browser.bookmark_list));

    browser.bookmark_note.set_wrap(true);
    browser.bookmark_note.set_xalign(0.0);
    browser.bookmark_note.add_css_class("sidebar-note");

    // Everything the fold takes away goes in one box, and the box is what
    // expands — so a collapsed sidebar gives its height back to nothing,
    // because there is nothing under it to give it to.
    let body = browser.sidebar_body.clone();
    body.set_orientation(Orientation::Vertical);
    body.set_vexpand(true);
    body.append(&scroller);
    body.append(&browser.bookmark_note);
    side.append(&body);

    let keys = gtk4::EventControllerKey::new();
    keys.connect_key_pressed(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        #[upgrade_or]
        gtk4::glib::Propagation::Proceed,
        move |_, key, _, state| {
            let action = b
                .keymap
                .borrow()
                .pressed(keymap::Scope::Bookmarks, key, state);
            if action == Some(keymap::Action::ForgetBookmark) {
                forget_selected_bookmark(&b);
                return glib::Propagation::Stop;
            }
            let mods = Mods::of(state);
            let (plain, shift) = (mods.plain(), mods.shift);
            if plain && matches!(key, gtk4::gdk::Key::Tab | gtk4::gdk::Key::ISO_Left_Tab) {
                // The sidebar is the first stop on the cycle, so Tab goes into the
                // local pane and Shift+Tab wraps round to the queue.
                step(&b, Stop::Bookmarks, !shift);
                return glib::Propagation::Stop;
            }
            if mods.bare()
                && key == gtk4::gdk::Key::Escape
                && !b.bookmark_filter.borrow().is_empty()
            {
                b.bookmark_filter.borrow_mut().clear();
                draw_bookmarks(&b);
                return glib::Propagation::Stop;
            }
            if mods.bare() && key == gtk4::gdk::Key::BackSpace {
                let emptied = {
                    let mut filter = b.bookmark_filter.borrow_mut();
                    filter.pop();
                    filter.is_empty()
                };
                let _ = emptied;
                draw_bookmarks(&b);
                return glib::Propagation::Stop;
            }
            // Typing filters, the same as in a pane.
            if plain && !mods.ctrl {
                if let Some(c) = key.to_unicode().filter(|c| !c.is_control()) {
                    b.bookmark_filter.borrow_mut().push(c);
                    draw_bookmarks(&b);
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        }
    ));
    browser.bookmark_list.add_controller(keys);

    side
}

/// Read the saved list, and say so if it could not be read.
///
/// A parse failure is reported in the sidebar itself rather than swallowed:
/// the list is hand-editable, and a silently empty sidebar is how a user
/// concludes their bookmarks are gone.
fn load_bookmarks(browser: &Rc<Browser>) {
    let Some(path) = Bookmarks::path() else {
        return;
    };
    let (list, problem) = Bookmarks::load(&path);
    if let Some(problem) = problem {
        tracing::warn!(%problem, "bookmarks");
        browser.error.set_text(&problem);
    }
    *browser.bookmarks.borrow_mut() = list;
}

/// Write the list back, reporting a failure rather than losing it quietly.
///
/// Then every other tab re-reads it. The file is the one truth and each
/// browser holds a copy; a tab that kept an old copy would write it back over
/// this one the next time its panes moved, and the bookmark saved here would
/// be gone with nothing on screen to say so.
fn save_bookmarks(browser: &Rc<Browser>) {
    let Some(path) = Bookmarks::path() else {
        return;
    };
    if let Err(e) = browser.bookmarks.borrow().save(&path) {
        tracing::warn!(error = %e, "could not save bookmarks");
        browser.error.set_text(&format!("Bookmarks not saved: {e}"));
        return;
    }
    bookmarks_changed(Some(browser.tab_id));
}

/// An import from the connect sheet has no originating browser. Refresh all
/// open copies before the next navigation can write an old list over the file.
pub(super) fn bookmarks_changed(origin: Option<u64>) {
    for other in live() {
        if origin != Some(other.tab_id) {
            reload_bookmarks(&other);
        }
    }
}

/// Take another tab's change to the bookmarks file.
///
/// The active row is found again by place rather than kept by index: the
/// other tab may have deleted a row above it, and an index that survived
/// that would point at the wrong bookmark — the one that would then be
/// silently rewritten as this tab's panes moved.
fn reload_bookmarks(browser: &Rc<Browser>) {
    load_bookmarks(browser);
    let here = browser.remote.here();
    let at = browser
        .bookmarks
        .borrow()
        .items()
        .iter()
        .position(|b| b.host == browser.host && b.remote == here);
    browser.active_bookmark.set(at);
    draw_bookmarks(browser);
}

/// Redraw the sidebar from the list and the filter.
fn draw_bookmarks(browser: &Rc<Browser>) {
    // The tab wears the label of the bookmark the session is sitting on. Done
    // here because this runs on every change to which row that is — arrival,
    // opening a bookmark, saving one, relabelling — and a second place to
    // remember would be the one that forgets.
    let label = browser.active_bookmark.get().and_then(|i| {
        browser
            .bookmarks
            .borrow()
            .items()
            .get(i)
            .and_then(|row| row.label())
    });
    if let Some(tab) = browser.tab.upgrade() {
        tab.set_label(label);
    }
    // Which bookmark was selected, by identity rather than by position: the
    // rows are about to be rebuilt, and a filter changes what position means.
    // Without this, pressing Enter on a row left the keyboard nowhere — the row
    // it was on had been destroyed by the redraw that Enter caused.
    let was_selected = browser.bookmark_list.selected_row().and_then(|row| {
        browser
            .bookmark_rows
            .borrow()
            .get(row.index().max(0) as usize)
            .copied()
    });
    let had_focus = browser
        .bookmark_list
        .selected_row()
        .is_some_and(|row| row.has_focus());

    while let Some(child) = browser.bookmark_list.first_child() {
        browser.bookmark_list.remove(&child);
    }
    let list = browser.bookmarks.borrow();
    let filter = browser.bookmark_filter.borrow().clone();
    // `sections` is the render plan — unfiled first, then the folders in the
    // user's own order. The widget renders that decision rather than making it,
    // which is why "what order do folders come in" is a tested question over in
    // `bookmarks` and not a sort call here.
    let sections = list.sections(&filter);
    let visible: Vec<(usize, &crate::bookmarks::Row)> =
        sections.iter().flat_map(|s| s.rows.clone()).collect();

    let mut indices = Vec::with_capacity(visible.len() + sections.len());
    for section in &sections {
        if let Some(group) = section.group {
            // A heading, not a bookmark: it is in the list so the rows beneath
            // it read as belonging to it, and unselectable so the keyboard
            // walks past it rather than stopping on something with no action.
            let heading = ListBoxRow::new();
            heading.add_css_class("bookmark-group");
            heading.set_selectable(false);
            heading.set_activatable(false);
            let label = text(group, &["section-label"]);
            label.set_xalign(0.0);
            heading.set_child(Some(&label));
            // A heading is a drop target too, and that is the whole reason
            // groups are stored separately from the rows: a folder you have
            // just made and not filled has no rows to aim at, so without this
            // it would be a folder you could never put anything in.
            accept_bookmark_drop(browser, heading.upcast_ref(), Some(group), None);
            browser.bookmark_list.append(&heading);
            indices.push(None);
        }
        for (index, bookmark) in &section.rows {
            indices.push(Some(*index));
            let row = ListBoxRow::new();
            row.add_css_class("bookmark-row");
            if browser.active_bookmark.get() == Some(*index) {
                row.add_css_class("here");
            }
            let line = shell(&["bookmark-line"]);
            line.set_orientation(Orientation::Horizontal);
            line.set_spacing(8);
            // The label first, because its whole job is to be seen before the
            // name is read: PROD on a row you are about to open is a warning
            // that arrives in time to stop you.
            if let Some(label) = bookmark.label() {
                let tag = text(label.tag(), &["bookmark-tag", label.css_class()]);
                tag.set_valign(Align::Center);
                line.append(&tag);
            }
            let name = text(&bookmark.name, &["bookmark-name"]);
            name.set_hexpand(true);
            name.set_xalign(0.0);
            name.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
            line.append(&name);
            // The host, when the name does not already say it. A column of rows
            // all captioned with a host they already name is noise.
            if !bookmark.name.contains(&bookmark.host) {
                let host = text(&bookmark.host, &["bookmark-host"]);
                host.set_valign(Align::Center);
                line.append(&host);
            }
            row.set_child(Some(&line));
            attach_bookmark_drag(browser, &row, *index, section.group);
            browser.bookmark_list.append(&row);
        }
    }
    *browser.bookmark_rows.borrow_mut() = indices;

    if let Some(row) = was_selected
        .filter(Option::is_some)
        .and_then(|wanted| {
            // Over the *list* rows, not the bookmarks: headings shift every
            // position below them, and reselecting by bookmark position would
            // land on a neighbour.
            browser
                .bookmark_rows
                .borrow()
                .iter()
                .position(|slot| *slot == wanted)
        })
        .and_then(|at| browser.bookmark_list.row_at_index(at as i32))
    {
        browser.bookmark_list.select_row(Some(&row));
        if had_focus {
            row.grab_focus();
        }
    }

    browser
        .bookmark_filter_label
        .set_visible(!filter.is_empty());
    browser.bookmark_filter_label.set_text(&filter);
    browser
        .bookmark_note
        .set_text(&match (list.is_empty(), visible.len()) {
            // The only place the shortcut is written down, and the only time there
            // is room to write it.
            (true, _) => shortcut_hint(
                browser,
                keymap::Action::BookmarkHere,
                "No bookmarks yet. Save this location from a pane",
            ),
            (false, 0) => format!("No bookmark matches “{filter}”."),
            (false, n) => {
                let mut note = format!("{n} saved · Enter opens");
                if let Some(binding) = browser
                    .keymap
                    .borrow()
                    .binding(keymap::Action::ForgetBookmark)
                {
                    note.push_str(&format!(" · {} forgets", binding.label()));
                }
                note
            }
        });
}

/// Save where the window is, and select the row for it.
fn bookmark_here(pane: &Rc<Pane>) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let (local, remote) = (browser.local.here(), browser.remote.here());
    if local.is_empty() || remote.is_empty() {
        return;
    }
    let index = browser.bookmarks.borrow_mut().save_place(Bookmark {
        name: Bookmark::suggested_name(&browser.host, &remote),
        host: browser.host.clone(),
        remote,
        local,
    });
    browser.active_bookmark.set(Some(index));
    save_bookmarks(&browser);
    draw_bookmarks(&browser);
    let name = browser
        .bookmarks
        .borrow()
        .items()
        .get(index)
        .map(|b| b.name.clone())
        .unwrap_or_default();
    browser.status.set_text(&format!("Saved “{name}”"));
}

/// Make a bookmark row draggable, and a place other rows can be dropped.
///
/// Re-filing is a *drag*, not a menu, because the thing being expressed is an
/// order and a grouping — both spatial. The decisions about what a move does to
/// the indices around it live in `bookmarks::move_row` and are tested there;
/// this only says which row went where.
fn attach_bookmark_drag(
    browser: &Rc<Browser>,
    row: &ListBoxRow,
    index: usize,
    group: Option<&str>,
) {
    let source = gtk4::DragSource::new();
    source.set_actions(gtk4::gdk::DragAction::MOVE);
    source.connect_prepare(move |_, _, _| {
        Some(gtk4::gdk::ContentProvider::for_value(
            &crate::drag::encode_bookmark(index).to_value(),
        ))
    });
    row.add_controller(source);

    accept_bookmark_drop(browser, row.upcast_ref(), group, Some(index));
}

/// Accept a dragged bookmark onto `widget`, filing it into `group`.
///
/// `before` is the row it lands in front of, or `None` to land at the end of
/// the section — which is what a heading means.
fn accept_bookmark_drop(
    browser: &Rc<Browser>,
    widget: &gtk4::Widget,
    group: Option<&str>,
    before: Option<usize>,
) {
    let target = gtk4::DropTarget::new(String::static_type(), gtk4::gdk::DragAction::MOVE);
    let group = group.map(str::to_owned);
    target.connect_drop(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        #[upgrade_or]
        false,
        move |target, value, _, _| {
            if !internal_drag(target) {
                return false;
            }
            let Ok(payload) = value.get::<String>() else {
                return false;
            };
            // Strict: a text drop from another application must not be read as an
            // index into somebody's saved connections.
            let Some(from) = crate::drag::decode_bookmark(&payload) else {
                return false;
            };
            {
                let mut list = b.bookmarks.borrow_mut();
                // Position within the target section. `move_row` is what decides
                // how the indices around it shift, and it is tested — filing the
                // first of three rows must not renumber the other two, or the
                // sidebar acts on somebody else's bookmark one gesture later.
                let position = before.unwrap_or(usize::MAX);
                if list.move_row(from, group.as_deref(), position).is_none() {
                    return false;
                }
            }
            save_bookmarks(&b);
            draw_bookmarks(&b);
            b.status.set_text(&match &group {
                Some(name) => format!("Filed under {name}."),
                None => "Moved out of its folder.".to_owned(),
            });
            true
        }
    ));
    widget.add_controller(target);
}

thread_local! {
    /// The window currently on screen, so the settings screen can ask it to
    /// re-read the layout preferences without being handed a reference through
    /// four call sites. Weak, because the settings screen must never be the
    /// reason a closed window is still alive.
    ///
    /// The same shape as `window.rs`'s `THEME`, and for the same reason: a
    /// preference that changes has to reach the one window that exists, and
    /// threading a handle down to every dialog to achieve it is how one of them
    /// ends up not being told.
    ///
    /// A list since tabs: every open browser is on screen in the sense that
    /// matters, and a preference that reached only the current tab would
    /// leave the others drawn the old way until the user found out by
    /// switching.
    static LIVE: RefCell<Vec<Weak<Browser>>> = const { RefCell::new(Vec::new()) };
}

/// Every browser still alive, oldest first, dropping the ones that are not.
fn live() -> Vec<Rc<Browser>> {
    LIVE.with(|l| {
        let mut list = l.borrow_mut();
        list.retain(|w| w.strong_count() > 0);
        list.iter().filter_map(Weak::upgrade).collect()
    })
}

/// Hints follow focus into and out of lists. In particular, Enter
/// can confirm a cancellation once focus has left the active job.
fn watch_focus(browser: &Rc<Browser>, list: &gtk4::Widget, scope: keymap::Scope) {
    let focus = gtk4::EventControllerFocus::new();
    let weak = Rc::downgrade(browser);
    focus.connect_enter(move |_| {
        if let Some(browser) = weak.upgrade() {
            if browser.hint_scope.replace(Some(scope)) != Some(scope)
                || scope == keymap::Scope::Panel
            {
                draw_hints(&browser);
            }
        }
    });
    let weak = Rc::downgrade(browser);
    focus.connect_leave(move |_| {
        if let Some(browser) = weak.upgrade() {
            browser.hint_scope.set(None);
            draw_hints(&browser);
        }
    });
    list.add_controller(focus);
}

/// Put the key hints for wherever the keyboard is into the bottom strip.
///
/// Rebuilt rather than edited in place: the list is at most seven rows and
/// changes only when focus moves between lists, so the cheapest correct thing
/// is also the cheapest thing.
fn draw_hints(browser: &Rc<Browser>) {
    while let Some(old) = browser.hint_bar.first_child() {
        browser.hint_bar.remove(&old);
    }
    let map = browser.keymap.borrow();
    let hints = match browser.hint_scope.get() {
        None if browser.cancel_armed.get() && browser.cancel_all_button.is_focus() => {
            hints_view::confirm_cancellation()
        }
        Some(keymap::Scope::Panel) if browser.showing_history.get() => {
            let selected = browser.history_list.selected_row().and_then(|row| {
                browser
                    .history_ids
                    .borrow()
                    .get(row.index() as usize)
                    .map(Option::is_some)
            });
            hints_view::history(&map, selected)
        }
        Some(keymap::Scope::Panel) => {
            let selected = browser
                .queue_list
                .selected_row()
                .and_then(|row| job_at(browser, row.index()));
            hints_view::queue(
                &map,
                selected.as_ref().map(|(_, state)| state),
                browser.queue_has_pending.get(),
            )
        }
        scope => hints_view::hints(&map, scope),
    };
    for hint in hints {
        let pair = shell(&[]);
        pair.set_orientation(Orientation::Horizontal);
        pair.set_spacing(6);
        pair.append(&text(&hint.key, &["hint-key"]));
        pair.append(&text(hint.label, &["hint-label"]));
        browser.hint_bar.append(&pair);
    }
}

fn shortcut_hint(browser: &Browser, action: keymap::Action, text: &str) -> String {
    match browser.keymap.borrow().binding(action) {
        Some(binding) => format!("{text} ({})", binding.label()),
        None => text.to_owned(),
    }
}

/// Re-read the layout preferences and apply them. Called by the settings screen.
pub fn apply_layout_now() {
    for browser in live() {
        apply_layout(&browser);
        // The queue draws its own rows and only redraws when the daemon says
        // something changed, so swapping the owl for the bar would otherwise
        // wait for the next transfer — on an idle queue, for ever. Asking for
        // the rows again is cheap and makes the checkbox take effect while the
        // user is still looking at it.
        redraw_queue(&browser);
    }
}

/// Build the keymap from the saved settings, saying what it had to refuse.
///
/// Problems are logged rather than swallowed. A shortcut the file asked for and
/// did not get is exactly the thing a user will retry three times and conclude
/// is broken, and until the settings screen shows the report, the log is the
/// only place that can say which entry and why.
pub(crate) fn load_keymap() -> keymap::Keymap {
    let (map, report) =
        keymap::Keymap::from_overrides(&owlery_settings::Settings::current().shortcuts);
    for problem in report.problems() {
        if problem.is_safety() {
            tracing::warn!("{}", problem.sentence());
        } else {
            tracing::info!("{}", problem.sentence());
        }
    }
    map
}

/// Flip one of the two window-level pane modes from a shortcut.
///
/// Goes through the buttons rather than the flags, so the toggle on screen and
/// the state behind it cannot disagree — a shortcut that set the flag directly
/// would leave a button showing the opposite of what is happening.
fn toggle_pair_mode(browser: &Rc<Browser>, action: keymap::Action) {
    let button = match action {
        keymap::Action::ToggleSyncBrowsing => &browser.sync_button,
        _ => &browser.compare_button,
    };
    button.set_active(!button.is_active());
}

/// Whether the local pane is on screen.
fn single_pane_shows_local(browser: &Rc<Browser>) -> bool {
    browser
        .local_pane_widget
        .borrow()
        .as_ref()
        .is_some_and(gtk4::prelude::WidgetExt::is_visible)
}

/// Put the window's layout preferences on screen.
///
/// One function for both, called at startup and whenever the settings change,
/// because "what the window looks like" being assembled from two places is how
/// one of them gets forgotten on the path that does not go through the settings
/// screen.
fn apply_layout(browser: &Rc<Browser>) {
    let settings = owlery_settings::Settings::current();

    // Hidden, not emptied: a bar that is off should cost the window its height
    // back, and a user turning it on mid-session should get the hints for
    // where their keyboard already is rather than for wherever it was when the
    // window opened.
    browser.hint_bar.set_visible(settings.hints);
    if settings.hints {
        draw_hints(browser);
    }

    if let Some(local) = browser.local_pane_widget.borrow().as_ref() {
        let show = !settings.single_pane;
        local.set_visible(show);
        // The keyboard must not be left on a pane that has just gone. Moving it
        // to the remote pane rather than nowhere: the cycle would find its way
        // eventually, but "eventually" is after the next keystroke went
        // somewhere the user was not looking.
        if !show && browser.local.list.focus_child().is_some() {
            focus_pane(browser, Side::Remote);
        }
    }

    // The fold, restored from last session. Applied here rather than only when
    // the button is pressed, which is this function's whole reason for
    // existing: a preference honoured on one of the two paths is a preference
    // that comes back wrong the next time the window opens.
    show_bookmarks_fold(browser, settings.bookmarks_collapsed);

    // Density is a class on the card, so every row, header and panel inside it
    // answers to one switch rather than each carrying its own idea of compact.
    let card = browser.window.child();
    if let Some(card) = card {
        if settings.dense {
            card.add_css_class("dense");
        } else {
            card.remove_css_class("dense");
        }
    }
}

/// Forget the selected row.
fn forget_selected_bookmark(browser: &Rc<Browser>) {
    let Some(row) = browser.bookmark_list.selected_row() else {
        return;
    };
    // Released before anything redraws, for the reason above.
    let picked = browser
        .bookmark_rows
        .borrow()
        .get(row.index().max(0) as usize)
        .copied()
        .flatten();
    let Some(index) = picked else {
        return;
    };
    let Some(gone) = browser.bookmarks.borrow_mut().remove(index) else {
        return;
    };
    // Every row after it shifts down by one, so a remembered position that is
    // not adjusted starts pointing at its neighbour.
    browser
        .active_bookmark
        .set(match browser.active_bookmark.get() {
            Some(active) if active == index => None,
            Some(active) if active > index => Some(active - 1),
            other => other,
        });
    save_bookmarks(browser);
    draw_bookmarks(browser);
    browser.status.set_text(&format!("Forgot “{}”", gone.name));
}

/// Go to a saved place.
///
/// On the host we are already connected to this is two navigations and no
/// network handshake. On another host it is a fresh connection, which goes back
/// through the host-key check and the credential prompt rather than around
/// them — a bookmark is a shortcut through the *navigation*, never through the
/// checks, and a saved row must not be a way to reach a host whose key changed
/// without being told.
fn open_bookmark(browser: &Rc<Browser>, index: usize) {
    let Some(bookmark) = browser.bookmarks.borrow().items().get(index).cloned() else {
        return;
    };

    if bookmark.host == browser.host {
        browser.active_bookmark.set(Some(index));
        draw_bookmarks(browser);
        navigate(&browser.local, bookmark.local.clone(), Navigation::Load);
        navigate(&browser.remote, bookmark.remote.clone(), Navigation::Load);
        browser
            .status
            .set_text(&format!("Opened “{}”", bookmark.name));
        return;
    }

    // Another host opens in a new tab, and this session stays as it is. It
    // used to close it — the only option with one window — which is the
    // FileZilla "abort previous connection?" prompt without the prompt. This
    // tab is not on that bookmark, so its active row does not change either.
    tracing::info!(from = %browser.host, "opening a bookmark on another host in a new tab");
    let Some(tab) = browser.tab.upgrade().and_then(|t| t.open_beside()) else {
        return;
    };
    crate::window::check_host_key(
        &tab,
        browser.rt.clone(),
        Target {
            host: bookmark.host.clone(),
            config_file: browser.config_file.clone(),
        },
        crate::window::Start {
            remote: Some(bookmark.remote.clone()),
            local: Some(bookmark.local.clone()),
        },
        true,
    );
}

/// Note where the panes have got to, against the row we came in on.
///
/// Only when something actually moved, because this writes to disk and a pane
/// redraw is not rare.
fn remember_place(pane: &Rc<Pane>) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let Some(index) = browser.active_bookmark.get() else {
        return;
    };
    let (local, remote) = (browser.local.here(), browser.remote.here());
    // During startup one pane has a path and the other does not; saving then
    // would record half a place.
    if local.is_empty() || remote.is_empty() {
        return;
    }
    if browser
        .bookmarks
        .borrow_mut()
        .remember_folders(index, &local, &remote)
    {
        save_bookmarks(&browser);
    }
}

/// Move the keyboard to the sidebar. False when there is nothing on it, so Tab
/// can skip a stop that would look like Tab doing nothing.
fn focus_bookmarks(browser: &Rc<Browser>) -> bool {
    // A folded sidebar is not a stop. This is the same answer `focus_pane`
    // gives for a hidden local pane, and it is deliberately the *only* place
    // the cycle learns about the fold: `step` already walks past anything that
    // says no, so collapsing cannot leave Tab landing on an invisible list.
    if browser.sidebar_collapsed() {
        return false;
    }
    let list = &browser.bookmark_list;
    let Some(row) = list.selected_row().or_else(|| list.row_at_index(0)) else {
        return false;
    };
    list.select_row(Some(&row));
    row.grab_focus();
    true
}

/// Fold the sidebar away, or unfold it, and remember which.
///
/// The bookmarks themselves are not touched — this hides a list, it does not
/// forget anything — so the only durable effect is the one line in the
/// settings file.
fn toggle_bookmarks(browser: &Rc<Browser>) {
    let collapsing = !browser.sidebar_collapsed();
    // The keyboard must not be left on a list that is about to go. Moving it
    // to a pane rather than nowhere, for `apply_layout`'s reason about the
    // hidden local pane: the cycle would find its way eventually, and
    // "eventually" is after the next keystroke went somewhere unwatched.
    // The local pane is hidden in single-pane mode, so it can refuse; the
    // remote one is the fallback, exactly as `apply_layout` falls back when the
    // local pane disappears out from under the keyboard.
    if collapsing
        && browser.bookmark_list.focus_child().is_some()
        && !focus_pane(browser, Side::Local)
    {
        focus_pane(browser, Side::Remote);
    }
    show_bookmarks_fold(browser, collapsing);
    remember_bookmarks_fold(collapsing);
    // Unfolding should give the keyboard somewhere to be if it was the sidebar
    // the user reached for; folding already moved it above.
    if !collapsing {
        focus_bookmarks(browser);
    }
}

/// Put the fold on screen. Called by the toggle and by `apply_layout`, so the
/// startup path and the toggling path cannot drift apart.
fn show_bookmarks_fold(browser: &Rc<Browser>, collapsed: bool) {
    browser.sidebar_body.set_visible(!collapsed);
    // The heading text goes with the body; the arrow stays. What is left is a
    // strip the width of one control, which is the space the fold was asked
    // for — a folded sidebar still holding its title open has given nothing
    // back. The tooltip carries the meaning the word was carrying.
    browser.sidebar_title.set_visible(!collapsed);
    if collapsed {
        browser.sidebar_root.add_css_class("collapsed");
    } else {
        browser.sidebar_root.remove_css_class("collapsed");
    }
    // The arrow points at what pressing it will do, which is the convention
    // every disclosure triangle follows: right means "there is more this way".
    browser.sidebar_toggle.set_icon_name(if collapsed {
        "pan-end-symbolic"
    } else {
        "pan-down-symbolic"
    });
    crate::window::describe_icon(
        &browser.sidebar_toggle,
        &shortcut_hint(
            browser,
            keymap::Action::ToggleBookmarks,
            if collapsed {
                "Show bookmarks"
            } else {
                "Hide bookmarks"
            },
        ),
    );
    // A filter left behind a fold is a filter nobody can see and nobody can
    // clear: the sidebar would come back showing three of thirty bookmarks
    // with no visible reason. Dropping it on the way in is the only answer
    // that cannot confuse somebody a week later.
    if collapsed && !browser.bookmark_filter.borrow().is_empty() {
        browser.bookmark_filter.borrow_mut().clear();
        draw_bookmarks(browser);
    }
}

/// Write the fold to the settings file.
///
/// Failure is logged and swallowed, exactly as `remember_conflict_answer` does
/// it: the fold still applies to this window, and only the remembering is lost.
fn remember_bookmarks_fold(collapsed: bool) {
    let Some(path) = owlery_settings::Settings::path() else {
        return;
    };
    let (mut settings, problem) = owlery_settings::Settings::load(&path);
    if problem.is_some() || settings.read_only() {
        tracing::warn!("settings file unreadable; the sidebar folded but was not remembered");
        return;
    }
    settings.bookmarks_collapsed = collapsed;
    if let Err(e) = settings.save(&path) {
        tracing::warn!(error = %e, "could not save the sidebar fold");
    }
}

/// Move the keyboard to a pane, landing on whatever it had selected.
///
/// Returning to the previous selection rather than the top: a user who tabs
/// across to check something and back expects to find their place, and a pane
/// that resets to `..` every time makes Tab feel destructive.
fn focus_pane(browser: &Rc<Browser>, side: Side) -> bool {
    // A hidden pane is not a stop. `step` walks past a `false` here, so
    // single-pane mode needs no second copy of the cycle — which is the whole
    // reason the cycle is a list and landing is a question.
    if side == Side::Local && !single_pane_shows_local(browser) {
        return false;
    }
    let pane = match side {
        Side::Local => &browser.local,
        Side::Remote => &browser.remote,
    };
    // `selected_row` returns nothing in Multiple mode, so ask for the set and
    // take the first — the row the user would say is "where they were".
    let row = pane
        .list
        .selected_rows()
        .into_iter()
        .next()
        .or_else(|| pane.list.row_at_index(0));
    match row {
        Some(row) => {
            row.grab_focus();
            true
        }
        None => false,
    }
}

/// Move the keyboard to the queue, skipping it when it is empty — a stop with
/// nothing on it is a Tab press that appears to do nothing.
fn focus_queue_of(browser: &Rc<Browser>) -> bool {
    // Whichever list is on screen. Tabbing to a hidden one would look like Tab
    // doing nothing.
    let list = if browser.showing_history.get() {
        &browser.history_list
    } else {
        &browser.queue_list
    };
    match list.selected_row().or_else(|| list.row_at_index(0)) {
        Some(row) => {
            list.select_row(Some(&row));
            row.grab_focus();
            true
        }
        None => false,
    }
}

fn column_heads() -> GBox {
    let row = shell(&["col-heads"]);
    row.set_orientation(Orientation::Horizontal);

    let name = text("NAME", &["col-head"]);
    name.set_hexpand(true);
    row.append(&name);

    // No MODIFIED column: SFTP need not send a time and we do not ask, so it
    // would be permanently blank on the remote side — and a column that is blank
    // on one pane and full on the other stops the two being peers.
    let mode = text("PERMISSIONS", &["col-head", "col-mode"]);
    mode.set_xalign(0.0);
    row.append(&mode);

    let size = text("SIZE", &["col-head", "col-size"]);
    size.set_xalign(1.0);
    row.append(&size);
    row
}

// ---------------------------------------------------------------------------
// Navigation
// ---------------------------------------------------------------------------

fn go_up(pane: &Rc<Pane>, how: Navigation) {
    if let Some(up) = parent_of(&pane.here()) {
        navigate(pane, up, how);
    }
}

fn refresh(pane: &Rc<Pane>) {
    let here = pane.here();
    if !here.is_empty() {
        navigate(pane, here, Navigation::Refresh);
    }
}

fn navigate(pane: &Rc<Pane>, target: String, how: Navigation) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    if how != Navigation::Refresh {
        stop_measuring(pane);
        browser.status.set_text(&format!("Opening {target}…"));
    }
    if how.leads() || how == Navigation::Load {
        browser
            .last_move
            .set(browser.last_move.get().wrapping_add(1));
    }
    accept_listing(pane, how, target, |path| pane.source.navigate(path));
}

fn accept_listing(
    pane: &Rc<Pane>,
    how: Navigation,
    target: String,
    load: impl FnOnce(String) -> oneshot::Receiver<Landed>,
) {
    let Some(id) = pane.listings.borrow_mut().begin(how, &target) else {
        return;
    };
    let from = pane.here();
    let revision = pane.browser.borrow().upgrade().map(|b| b.last_move.get());
    let rx = load(target);
    let weak = Rc::downgrade(pane);
    glib::spawn_future_local(async move {
        let reply = rx.await;
        let Some(pane) = weak.upgrade() else { return };
        let Some(dirty) = pane.listings.borrow_mut().finish(id) else {
            return;
        };
        let background = how == Navigation::Refresh;
        let current = pane
            .browser
            .borrow()
            .upgrade()
            .is_some_and(|b| Some(b.last_move.get()) == revision);
        match reply {
            Ok(Ok((path, entries))) => {
                tracing::info!(side = ?pane.side, %path, refresh = background, "pane listed");
                render(&pane, &path, &entries, background);
                if current && how.leads() && from != path {
                    follow_along(&pane, &from, &path);
                }
            }
            Ok(Err(reason)) => fail(&pane, &reason),
            Err(_) => fail(&pane, "The listing did not finish. Refresh to try again."),
        }
        if current && how == Navigation::FromHeader {
            if let Some(browser) = pane.browser.borrow().upgrade() {
                focus_pane(&browser, pane.side);
            }
        }
        if dirty && pane.here() == from {
            refresh(&pane);
        }
    });
}

/// Move the other pane, if the user asked the panes to move together.
///
/// Only after this pane has actually landed: following a move that then failed
/// would leave the two panes further apart than before, which is the one thing
/// a synchronised pair must not do.
fn follow_along(pane: &Rc<Pane>, from: &str, to: &str) {
    use crate::sync_browse::{follow, Follow};

    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    if !browser.sync_browsing.get() {
        return;
    }
    let other = match pane.side {
        Side::Local => Rc::clone(&browser.remote),
        Side::Remote => Rc::clone(&browser.local),
    };
    let there = other
        .listings
        .borrow()
        .follow_target
        .clone()
        .unwrap_or_else(|| other.here());
    // Nowhere to follow from yet — the other pane has not had a listing.
    if there.is_empty() {
        return;
    }
    match follow(from, to, &there) {
        Follow::To(target) if target != there => navigate(&other, target, Navigation::Follow),
        Follow::To(_) => {}
        Follow::Stay(why) => {
            // Said, not swallowed. A synchronised pane that silently stops
            // tracking is indistinguishable from a bug, and the user is about
            // to act on what they think is on screen.
            browser
                .status
                .set_text(&format!("{} pane {}", other.side.badge(), why.message()));
        }
    }
}

/// Redraw the clickable path.
///
/// Every crumb carries the whole path it goes to, decided in
/// [`crate::path_bar`] — a widget that rebuilt the path by joining the labels
/// it drew would be a second walk, and the one that drifted would be the one
/// the click used.
fn draw_crumbs(pane: &Rc<Pane>) {
    use crate::path_bar::{trail, Crumb, MAX_CRUMBS};

    while let Some(child) = pane.crumbs.first_child() {
        pane.crumbs.remove(&child);
    }
    let here = pane.here();
    pane.crumbs.set_tooltip_text(Some(&here));
    let parent = parent_of(&here);
    pane.up.set_sensitive(parent.is_some());
    let tip = match parent {
        Some(path) => format!("Up one folder to {path}"),
        None => "Already at the filesystem root".to_owned(),
    };
    // Keep the visible name stable. GTK discards a description that duplicates
    // the accessible name, which hid the destination from AT-SPI clients.
    pane.up.set_tooltip_text(Some(&tip));
    pane.up.update_property(&[
        gtk4::accessible::Property::Label("Up"),
        gtk4::accessible::Property::Description(&tip),
    ]);

    for crumb in trail(&here, MAX_CRUMBS) {
        match crumb {
            Crumb::Place(place) => {
                let button = Button::with_label(&place.label);
                // Counting crumbs does not bound a single directory name. A
                // label's full natural width otherwise becomes the pane's
                // minimum, and equal panes double it beyond a small monitor.
                if let Some(label) = button.child().and_downcast::<gtk4::Label>() {
                    label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
                    label.set_max_width_chars(14);
                }
                button.add_css_class("crumb");
                button.set_valign(Align::Center);
                // The one you are already in is not a place to go. Insensitive
                // rather than absent, so the bar does not change width as you
                // move and the last crumb still reads as "you are here".
                button.set_sensitive(!place.current);
                if place.current {
                    button.add_css_class("crumb-current");
                }
                button.set_tooltip_text(Some(&place.path));
                let target = place.path.clone();
                button.connect_clicked(glib::clone!(
                    #[weak(rename_to = p)]
                    pane,
                    move |_| {
                        navigate(&p, target.clone(), Navigation::FromHeader);
                    }
                ));
                pane.crumbs.append(&button);
            }
            Crumb::Elided(folded) => {
                // Folded, never dropped: the "…" is a menu, so a middle segment
                // is still one click away rather than unreachable.
                let more = gtk4::MenuButton::new();
                more.set_label("…");
                more.add_css_class("crumb");
                more.set_valign(Align::Center);
                crate::window::describe_icon(&more, "Folders in between");
                let popover = gtk4::Popover::new();
                let list = shell(&["crumb-menu"]);
                list.set_spacing(2);
                for place in folded {
                    let item = Button::with_label(&place.label);
                    item.add_css_class("crumb");
                    item.set_tooltip_text(Some(&place.path));
                    let target = place.path.clone();
                    item.connect_clicked(glib::clone!(
                        #[weak(rename_to = p)]
                        pane,
                        #[weak(rename_to = pop)]
                        popover,
                        move |_| {
                            pop.popdown();
                            navigate(&p, target.clone(), Navigation::FromHeader);
                        }
                    ));
                    list.append(&item);
                }
                popover.set_child(Some(&list));
                more.set_popover(Some(&popover));
                pane.crumbs.append(&more);
            }
        }
    }
}

/// The menu behind the "places this pane has been" button.
fn history_popover(pane: &Rc<Pane>) -> gtk4::Popover {
    let popover = gtk4::Popover::new();
    let list = shell(&["crumb-menu"]);
    list.set_spacing(2);

    // `menu` omits where the pane already is: that entry would always be first
    // and always do nothing, which teaches people the menu is decorative.
    let places = pane.history.borrow().menu(&pane.here());
    if places.is_empty() {
        let empty = text("Nowhere else yet.", &["footnote"]);
        empty.set_halign(Align::Start);
        list.append(&empty);
    }
    for place in places {
        let item = Button::with_label(&crate::browse_view::basename(&place));
        item.add_css_class("crumb");
        item.set_tooltip_text(Some(&place));
        item.connect_clicked(glib::clone!(
            #[weak(rename_to = p)]
            pane,
            #[weak(rename_to = pop)]
            popover,
            move |_| {
                pop.popdown();
                navigate(&p, place.clone(), Navigation::FromHeader);
            }
        ));
        list.append(&item);
    }
    popover.set_child(Some(&list));
    popover
}

/// Right-click a row: the same actions the keys do, for the hand that is
/// already on the mouse.
///
/// **Every item here is an existing action, called through the same function
/// the key binding calls.** No item does work of its own. A menu that
/// reimplements "delete" is a second delete that will not have the
/// confirmation, the kept copy or the history entry the first one grew — and
/// nobody would notice until it mattered.
///
/// User research asks for this by name: the keyboard-first window was
/// the decision, and a window that is *only* keyboard-first tells the person
/// who reached for the mouse that they are holding it wrong.
fn install_context_menu(pane: &Rc<Pane>) {
    let click = gtk4::GestureClick::new();
    // Button 3 only. `set_button` rather than filtering inside the handler, so
    // a left click never even reaches this and cannot be swallowed by it — the
    // single-click-only-selects promise is `deliberate_activation`'s, and this
    // must not be able to break it.
    click.set_button(gtk4::gdk::BUTTON_SECONDARY);
    click.connect_pressed(glib::clone!(
        #[weak(rename_to = p)]
        pane,
        move |gesture, _, x, y| {
            // Claimed so the list's own click handling does not also run: without
            // this, a right click moves the selection twice and the menu opens on
            // a row the user did not aim at.
            gesture.set_state(gtk4::EventSequenceState::Claimed);
            open_context_menu(&p, x, y);
        }
    ));
    pane.list.add_controller(click);
}

/// Put the menu on screen, having first made the selection match what was
/// pointed at.
fn open_context_menu(pane: &Rc<Pane>, x: f64, y: f64) {
    // Right-clicking a row that is not in the selection selects it; right
    // clicking one that *is* leaves a multi-selection alone. That is what
    // every file manager does, and the reason is destructive: a menu that
    // silently reduced a fifty-file selection to one row would make "Delete"
    // mean something different from what the pane was showing a moment ago.
    let aimed = pane.list.row_at_y(y as i32);
    if let Some(row) = &aimed {
        if !row.is_selected() {
            pane.list.unselect_all();
            pane.list.select_row(Some(row));
        }
        // The keyboard follows the pointer, so Escape closes the menu and
        // leaves the person somewhere that answers keys.
        row.grab_focus();
    }

    let menu = context_menu(pane, aimed.as_ref());
    menu.set_parent(&pane.list);
    menu.set_has_arrow(false);
    menu.set_halign(Align::Start);
    menu.set_pointing_to(Some(&gtk4::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    // A popover parented to a widget has to be unparented or it leaks the
    // whole menu every time somebody right-clicks.
    menu.connect_closed(|pop| pop.unparent());
    menu.popup();
}

/// Build the menu for what is selected right now.
fn context_menu(pane: &Rc<Pane>, aimed: Option<&ListBoxRow>) -> gtk4::Popover {
    let popover = gtk4::Popover::new();
    let list = shell(&["context-menu"]);
    list.set_spacing(1);

    let names = selected_names(pane);
    let count = names.len();
    // The `..` row is navigation, not a file. Right-clicking it offers only
    // the things that are about the *folder* — there is nothing to rename.
    let on_parent = aimed
        .and_then(|row| usize::try_from(row.index()).ok())
        .and_then(|i| pane.rows.borrow().get(i).cloned())
        .is_some_and(|r| r.kind == Kind::Parent);
    let only_dirs = !names.is_empty()
        && names.iter().all(|n| {
            pane.rows
                .borrow()
                .iter()
                .find(|r| &r.name == n)
                .is_some_and(|r| r.kind == Kind::Dir)
        });

    // A click into the empty space below the last row offers the folder's
    // actions and nothing else. Without the `aimed.is_some()`, a right-click
    // on nothing would put "Delete" over a selection the user made a minute
    // ago and is no longer pointing at — the menu would be about rows that are
    // not under the pointer, which is the one thing a context menu may not be.
    let acting = count > 0 && !on_parent && aimed.is_some();
    let one = count == 1 && !on_parent && aimed.is_some();
    // The same rule for Measure size, which went without it: a folder
    // selected a minute ago, then a right-click on nothing, and the menu
    // offered to measure the folder the pointer was nowhere near.
    let only_dirs = only_dirs && acting;

    if acting {
        // Named for where they go, not "Copy" — the pane has no clipboard, and
        // a menu item called "Copy" beside one called "Paste" that does not
        // exist is a promise the window cannot keep. F5's own label.
        item(
            &list,
            &popover,
            pane,
            "Copy to the other pane",
            keymap::Action::CopyToOtherPane,
            copy_selection,
        );
        item(
            &list,
            &popover,
            pane,
            "Move to the other pane",
            keymap::Action::MoveToOtherPane,
            move_selection,
        );
        separator(&list);
    }
    if one {
        item(
            &list,
            &popover,
            pane,
            "Rename",
            keymap::Action::Rename,
            rename_selected,
        );
    }
    if only_dirs {
        item(
            &list,
            &popover,
            pane,
            "Measure size",
            keymap::Action::MeasureSize,
            measure_selection,
        );
    }
    if one && !only_dirs {
        item(
            &list,
            &popover,
            pane,
            "Edit here",
            keymap::Action::EditInPlace,
            edit_selection,
        );
    }
    if acting {
        item(
            &list,
            &popover,
            pane,
            "Delete",
            keymap::Action::DeleteSelection,
            delete_selection,
        );
        separator(&list);
    }

    // Always offered: these are about the folder the pane is in, so they are
    // the whole menu on a right-click into empty space.
    item(
        &list,
        &popover,
        pane,
        "New folder",
        keymap::Action::NewFolder,
        new_folder,
    );
    item(
        &list,
        &popover,
        pane,
        "Go to folder",
        keymap::Action::GoToFolder,
        go_to_folder,
    );

    if acting {
        separator(&list);
        // Last, and with no shortcut, because it is the only item here that is
        // new rather than a second way to press a key.
        let button = Button::with_label("Properties");
        button.add_css_class("context-item");
        button.set_has_frame(false);
        button.connect_clicked(glib::clone!(
            #[weak(rename_to = p)]
            pane,
            #[weak(rename_to = pop)]
            popover,
            move |_| {
                pop.popdown();
                show_properties(&p);
            }
        ));
        list.append(&button);
    }

    popover.set_child(Some(&list));
    popover
}

/// One row of the menu: a label, the key that does the same thing, and the
/// function both of them call.
///
/// The key is read from the keymap rather than written into the label, so a
/// rebound shortcut is right here without anybody remembering to come and
/// change it — the settings screen can move Delete to Ctrl+Backspace and this
/// menu says so.
fn item(
    list: &GBox,
    popover: &gtk4::Popover,
    pane: &Rc<Pane>,
    label: &str,
    action: keymap::Action,
    run: fn(&Rc<Pane>),
) {
    let row = shell(&[]);
    row.set_orientation(Orientation::Horizontal);
    row.set_spacing(18);
    let name = text(label, &[]);
    name.set_hexpand(true);
    name.set_wrap(false);
    row.append(&name);
    if let Some(binding) = pane
        .browser
        .borrow()
        .upgrade()
        .and_then(|b| b.keymap.borrow().binding(action))
    {
        let key = text(&binding.label(), &["context-key"]);
        key.set_wrap(false);
        row.append(&key);
    }

    let button = Button::new();
    button.set_child(Some(&row));
    button.add_css_class("context-item");
    button.set_has_frame(false);
    button.connect_clicked(glib::clone!(
        #[weak(rename_to = p)]
        pane,
        #[weak(rename_to = pop)]
        popover,
        move |_| {
            // Down first: several of these open a dialog, and a popover still up
            // when a modal appears is a popover that stays up behind it.
            pop.popdown();
            run(&p);
        }
    ));
    list.append(&button);
}

/// What the window already knows about the selection, said out loud.
///
/// Reads the listing the pane is already holding rather than asking the
/// server: `entries` is what the last listing returned, so this answers at
/// once and is stale in exactly the way the pane itself is.
fn show_properties(pane: &Rc<Pane>) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let names = selected_names(pane);
    let chosen: Vec<Entry> = pane
        .entries
        .borrow()
        .iter()
        .filter(|e| names.iter().any(|n| n == &e.name))
        .cloned()
        .collect();
    // Which machine, named the way the rest of the window names it: the host
    // alias for the far side, "This computer" for the near one. "Local" and
    // "Remote" are words about the program; the alias is a word about the
    // user's actual machines.
    let side = match pane.side {
        Side::Local => "This computer".to_owned(),
        Side::Remote => browser.host.clone(),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let facts = crate::properties::facts(&pane.here(), &side, &chosen, now);
    crate::properties::present(&browser.window(), &facts);
}

/// A hairline between groups of items.
fn separator(list: &GBox) {
    let rule = gtk4::Separator::new(Orientation::Horizontal);
    rule.add_css_class("context-rule");
    list.append(&rule);
}

/// Ctrl+G: type somewhere to go.
///
/// The decisions — what `~` means on this side, whether `~alice` can be
/// guessed at, what an empty box means — are all in [`crate::path_bar::resolve`]
/// and tested there. This asks, and reports what that answered.
fn go_to_folder(pane: &Rc<Pane>) {
    use crate::path_bar::{resolve, Destination};

    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let here = pane.here();
    let from = here.clone();
    let home = pane.home.borrow().clone();
    let p = Rc::clone(pane);
    crate::name_prompt::ask(
        &browser.window(),
        crate::name_prompt::Purpose::GoTo,
        "",
        &here,
        move |typed| {
            // The prompt does not hand the keyboard back to the pane that
            // asked: it fell to the first crumb in the header, so after Ctrl+G
            // a typed name and F5 went nowhere and Shift+Tab walked the header
            // (`tabs.sh`, 2026-10-31). The pane takes it once the listing
            // lands, or straight after the prompt has gone if nothing moves.
            match resolve(&typed, &from, home.as_deref()) {
                Destination::Go(target) => {
                    navigate(&p, target, Navigation::FromHeader);
                    return;
                }
                // Enter on an empty box is how a dialog is dismissed, not a
                // mistake to scold.
                Destination::Nowhere => {}
                Destination::Refused(why) => {
                    if let Some(b) = p.browser.borrow().upgrade() {
                        b.error.set_text(why.message());
                        b.error.set_visible(true);
                    }
                }
            }
            let p = Rc::clone(&p);
            glib::idle_add_local_once(move || {
                if let Some(b) = p.browser.borrow().upgrade() {
                    focus_pane(&b, p.side);
                }
            });
        },
    );
}

/// Replace a pane's contents.
fn render(pane: &Rc<Pane>, path: &str, entries: &[Entry], refreshing: bool) {
    let entries: Vec<_> = entries
        .iter()
        .filter(|entry| !owlery_daemon::engine::is_transfer_staging(&entry.name))
        .cloned()
        .collect();
    let n = entries.len();
    let listing = Listing::of(path, &entries);
    // A drop resolves relative names only in the pane they came from.
    // A replacement session on the same tab gets its own identifier.
    if *pane.path.borrow() != listing.path {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_FOLDER: AtomicU64 = AtomicU64::new(1);
        pane.folder_id
            .set(NEXT_FOLDER.fetch_add(1, Ordering::Relaxed));
        *pane.path.borrow_mut() = listing.path.clone();
    }
    pane.header_path.set_text(&listing.path);
    // The tab is named for where the remote pane is, so two tabs on one host
    // can be told apart by folder — and keep being, as they move.
    if let Some(browser) = pane.browser.borrow().upgrade() {
        let Some(tab) = browser.tab.upgrade() else {
            return;
        };
        match pane.side {
            Side::Remote => {
                tab.set_place(Place::at(&browser.host, &listing.path));
                // The bar names the folder the files would go to, and that
                // folder just changed.
                draw_inbox_bar(&browser);
            }
            // Not a title, but a workspace keeps it, so a restored tab opens
            // both panes where they were rather than one of them.
            Side::Local => tab.set_local(&listing.path),
        }
    }
    // The first place a pane lands is what `~` means on that side: the local
    // home, or whatever the server resolved at connect. Recorded once, because
    // afterwards the pane has moved and `here` is no longer home.
    if pane.home.borrow().is_none() {
        *pane.home.borrow_mut() = Some(listing.path.clone());
    }
    pane.history.borrow_mut().visit(&listing.path);
    draw_crumbs(pane);
    *pane.entries.borrow_mut() = entries;
    *pane.all.borrow_mut() = listing.rows;
    pane.measured.borrow_mut().clear();
    // A new directory is a new question, so the old filter does not follow us
    // into it — arriving somewhere with rows already hidden is how a user
    // concludes a directory is empty when it is not.
    pane.typed.borrow_mut().clear();
    // Arriving somewhere new, nothing is selected yet; `draw` would otherwise
    // carry the old directory's selection across by name. A refresh of the
    // same directory keeps it.
    if !refreshing {
        pane.list.unselect_all();
    }
    draw(pane);

    if let Some(browser) = pane.browser.borrow().upgrade() {
        if !refreshing {
            browser.error.set_visible(false);
            browser.status.set_text(&if n == 0 {
                "This directory is empty.".to_owned()
            } else {
                let items = if n == 1 { "item" } else { "items" };
                format!("{n} {items} in {path}")
            });
        }
    }
    // A bookmark is a place you return to, not a place you once were, so the
    // row the window came in on follows the panes as they move.
    remember_place(pane);
}

/// Rebuild the visible rows from `all` and the current filter.
fn draw(pane: &Rc<Pane>) {
    // Asked before the rows are torn down, and that ordering is the whole
    // trick: removing the focused row makes GTK hand focus to the next
    // focusable thing, which is the pane header's button. Asking afterwards
    // always answers "no", so navigating with Enter quietly left the keyboard
    // on "back to the connect sheet" — and the next Enter went there.
    let had_focus = pane.list.focus_child().is_some();
    // Also asked before the teardown, and for the same reason: the rows are
    // about to be replaced, and the selection lives on them. Measuring a folder
    // redrew the pane and left the user on ".." with the folder they had just
    // measured unselected — Ctrl+I then F5 would have sent the wrong thing.
    let keep: HashSet<String> = selected_names(pane).into_iter().collect();
    let typed = pane.typed.borrow().clone();
    let measured = pane.measured.borrow();
    // Every row, always. Typing used to remove the rows it did not match, and
    // that is the behaviour this replaces: the listing stays whole and the
    // keyboard moves through it.
    let visible: Vec<Row> = pane
        .all
        .borrow()
        .iter()
        .cloned()
        .map(|mut r| {
            // A measured folder shows its total where a file shows its size.
            // Written onto the drawn copy, never into `all`: the listing is
            // what the server said, and this is something we worked out.
            if r.kind == Kind::Dir {
                if let Some(cell) = measured.get(&r.name) {
                    r.size = Some(cell.clone());
                }
            }
            r
        })
        .collect();
    drop(measured);

    // Computed once per redraw rather than per row, and only when asked for.
    // The other pane's listing is read here rather than pushed in from there:
    // a pane that cached the far side's rows would be drawing a comparison
    // against a directory that has since been navigated away from.
    let marks = comparison_for(pane);

    while let Some(child) = pane.list.first_child() {
        pane.list.remove(&child);
    }
    for row in &visible {
        pane.list.append(&row_widget(
            row,
            marks.as_ref().and_then(|c| c.verdict(&row.name)),
        ));
    }
    // Where typing should land, worked out against the rows as drawn so the
    // index is the index the list box will use.
    let jump = browse_view::jump_target(&visible, &typed);
    *pane.rows.borrow_mut() = visible;

    // The chip shows what has been spelled out so far, so a type-ahead is never
    // invisible state — the complaint that started this was not knowing what
    // had happened or how to undo it. It lives in a one-line header beside a
    // host name and a path, so it carries the letters and nothing else; the
    // sentence goes in the status line.
    pane.typed_label.set_visible(!typed.is_empty());
    if !typed.is_empty() {
        pane.typed_label.set_text(&typed);
        if let Some(browser) = pane.browser.borrow().upgrade() {
            browser.status.set_text(&match jump {
                Some(i) => {
                    let name = pane.rows.borrow()[i].name.clone();
                    format!("{typed} — {name}. Escape clears it, Backspace shortens it")
                }
                // Named rather than silent. A keystroke that appears to do
                // nothing is the thing that makes people think a window is
                // broken, and the two keys that undo it are the answer.
                None => format!(
                    "Nothing here starts with {typed} — Escape clears it, Backspace shortens it"
                ),
            });
        }
    }

    // Focus and selection go on *after* the rows exist. Doing it on the list
    // box's `map` looked right and did nothing: the box is mapped empty and
    // filled a moment later, so there was no row to land on and the arrow keys
    // stayed dead until the user pressed Tab.
    //
    // Taking focus is limited to two cases, and the limit is the point. This
    // used to fire on *every* remote redraw, which was harmless while the panes
    // and the queue were the only places to be — and became a bug the moment
    // the sidebar existed, because a pane re-lists itself when a transfer
    // finishes, and that would pull the keyboard out of the sidebar mid-filter.
    // Now: keep the keyboard where it already is, and pull it in only on the
    // very first listing, so the window opens ready to type.
    // A jump wins over restoring the previous selection: the user has just
    // spelled something out, so where they were a moment ago is not where they
    // are asking to be. Grabbing focus is what scrolls the row into view inside
    // the scroller, which is the "scrolls to" half of the behaviour.
    if let Some(index) = jump.and_then(|i| i32::try_from(i).ok()) {
        if let Some(row) = pane.list.row_at_index(index) {
            pane.list.unselect_all();
            pane.list.select_row(Some(&row));
            row.grab_focus();
            scroll_into_view(&pane.list, &row);
            return;
        }
    }

    let kept: Vec<ListBoxRow> = pane
        .rows
        .borrow()
        .iter()
        .enumerate()
        .filter(|(_, r)| keep.contains(&r.name))
        .filter_map(|(i, _)| pane.list.row_at_index(i32::try_from(i).ok()?))
        .collect();
    if let Some(first) = kept.first() {
        for row in &kept {
            pane.list.select_row(Some(row));
        }
        if had_focus {
            first.grab_focus();
        }
    } else if let Some(first) = pane.list.row_at_index(0) {
        let arriving = pane.side == Side::Remote && !pane.arrived.get();
        pane.arrived.set(true);
        pane.list.select_row(Some(&first));
        if had_focus || arriving {
            first.grab_focus();
        }
    }
}

/// Bring `row` into the visible part of the list.
///
/// `grab_focus` is not enough and that is worth writing down, because it looks
/// like it should be: GTK scrolls to the focus widget when focus *moves* inside
/// an already-focused scroller, and a type-ahead jump usually happens while the
/// keyboard is somewhere else entirely. The row was selected and highlighted
/// correctly and stayed off screen — the "scrolls to" half of type-ahead simply
/// did not happen. Found by typing a letter in the real window and looking;
/// the selection was right in every way a test could have asked about.
///
/// Deferred to an idle. The rows were rebuilt a moment ago in `draw`, so at
/// this point the new row has no allocation yet and its bounds are zero —
/// scrolling now would scroll to the top of the list every time. The same
/// ordering trap `dialog::follow_focus` documents.
fn scroll_into_view(list: &ListBox, row: &ListBoxRow) {
    let Some(scroller) = list
        .ancestor(ScrolledWindow::static_type())
        .and_then(|w| w.downcast::<ScrolledWindow>().ok())
    else {
        return;
    };
    // Weak, so a pane torn down between now and the idle does not keep its
    // whole widget tree alive — and does not scroll something that is gone.
    let scroller = scroller.downgrade();
    let row = row.downgrade();
    glib::idle_add_local_once(move || {
        let (Some(scroller), Some(row)) = (scroller.upgrade(), row.upgrade()) else {
            return;
        };
        let Some(bounds) = row.compute_bounds(&scroller) else {
            return;
        };
        let adjustment = scroller.vadjustment();
        // Bounds are in visible-viewport coordinates; the adjustment is in
        // content coordinates. `clamp_page` scrolls the least it can get away
        // with, so a row already on screen does not jump under the eye.
        let top = adjustment.value() + f64::from(bounds.y());
        let bottom = top + f64::from(bounds.height());
        adjustment.clamp_page(top - 4.0, bottom + 4.0);
    });
}

/// This pane's marks, or `None` when comparison is off or there is nothing to
/// compare against.
fn comparison_for(pane: &Rc<Pane>) -> Option<crate::compare::Comparison> {
    let browser = pane.browser.borrow().upgrade()?;
    if !browser.compare_marks.get() {
        return None;
    }
    let other = match pane.side {
        Side::Local => &browser.remote,
        Side::Remote => &browser.local,
    };
    let there = other.entries.borrow();
    // Nothing listed on the far side yet. An empty comparison would mark every
    // row "only here", which is a statement about our own ignorance.
    if there.is_empty() {
        return None;
    }
    Some(crate::compare::Comparison::of(
        &pane.entries.borrow(),
        &there,
    ))
}

fn row_widget(row: &Row, mark: Option<crate::compare::Verdict>) -> ListBoxRow {
    let line = shell(&["file-row"]);
    line.set_orientation(Orientation::Horizontal);

    let icon = Image::from_icon_name(match row.kind {
        Kind::Parent => "go-up-symbolic",
        Kind::Dir => "folder-symbolic",
        Kind::File => "text-x-generic-symbolic",
    });
    icon.add_css_class("row-icon");
    icon.set_valign(Align::Center);
    line.append(&icon);

    let name = text(&row.name, &["row-name"]);
    name.set_hexpand(true);
    name.set_wrap(false);
    name.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    if row.kind != Kind::File {
        name.add_css_class("is-dir");
    }
    line.append(&name);

    // Between the name and the size, so a column of tags lines up and the eye
    // can run down it. Only the rows with something to report get one — see
    // `Verdict::tag`.
    if let Some(tag) = mark.and_then(crate::compare::Verdict::tag) {
        let chip = text(
            tag,
            &["row-mark", mark.expect("tag implies a verdict").css_class()],
        );
        chip.set_valign(Align::Center);
        chip.set_wrap(false);
        line.append(&chip);
    }

    // World-writable is one of the three things the palette reserves `danger`
    // for. Rendering it in the same grey as everything else tells the user in
    // the sense that a footnote tells the user.
    let mut mode_classes = vec!["row-meta", "col-mode"];
    if row.world_writable {
        mode_classes.push("world-writable");
    }
    let mode = text(row.mode.as_deref().unwrap_or(""), &mode_classes);
    mode.set_xalign(0.0);
    line.append(&mode);

    let size = text(row.size.as_deref().unwrap_or(""), &["row-meta", "col-size"]);
    size.set_xalign(1.0);
    line.append(&size);

    let container = ListBoxRow::new();
    container.set_child(Some(&line));
    container
}

/// The user activated row `index` — Enter, or a double-click.
fn activate(pane: &Rc<Pane>, index: i32) {
    let Ok(index) = usize::try_from(index) else {
        return;
    };
    let Some(row) = pane.rows.borrow().get(index).cloned() else {
        return;
    };

    let here = pane.here();
    match row.kind {
        // `parent_of` returning None means we are already at the root and the
        // row should not exist. Doing nothing beats navigating to "".
        Kind::Parent => go_up(pane, Navigation::Open),
        Kind::Dir => navigate(pane, child_of(&here, &row.name), Navigation::Open),
        // One file, through exactly the same machinery as F5 on fifty. Two code
        // paths for "send this over there" is two behaviours to keep in step.
        Kind::File => copy_names(pane, vec![row.name.clone()], false),
    }
}

/// The daemon has already accepted every request before this one. A failure
/// neither rolls those back nor authorises resending them.
fn stopped(browser: &Rc<Browser>, batch: Batch, done: usize, total: usize, reason: &str) {
    let progress = batch.stopped(done, total);
    tracing::warn!(done, total, reason, "batch interrupted");
    browser.status.set_text(&progress);
    browser.error.set_text(reason);
    browser.error.set_visible(true);
    refresh(&browser.local);
    refresh(&browser.remote);
}

async fn prepare_folders(browser: &Rc<Browser>, dest: &Pane, dirs: &[String]) -> bool {
    if dirs.is_empty() {
        return true;
    }
    let (done, reason) = match dest.source.create_dirs(dirs.to_owned()).await {
        Ok(Ok(())) => return true,
        Ok(Err(failure)) => failure,
        Err(_) => (
            0,
            "The destination did not confirm folder creation.".to_owned(),
        ),
    };
    stopped(browser, Batch::Folders, done, dirs.len(), &reason);
    false
}

type Reply = oneshot::Receiver<Result<u64, String>>;

/// The iterator creates requests lazily. Stop at the first refusal so that
/// the unsubmitted tail (especially the move's folder removals) stays put.
async fn submit(requests: impl Iterator<Item = Reply>) -> Result<usize, (usize, String)> {
    let mut done = 0;
    for request in requests {
        match request.await {
            Ok(Ok(_)) => done += 1,
            Ok(Err(reason)) => return Err((done, reason)),
            Err(_) => return Err((done, "The transfer daemon did not reply.".into())),
        }
    }
    Ok(done)
}

/// Report a failed navigation without moving.
///
/// Staying put matters: a pane that empties itself on an error has thrown away
/// the listing the user was reading and told them nothing they can act on.
fn fail(pane: &Rc<Pane>, reason: &str) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    browser.error.set_text(reason);
    browser.error.set_visible(true);
    let here = pane.here();
    browser.status.set_text(&if here.is_empty() {
        format!("{} pane could not open", pane.side.badge())
    } else {
        format!("Still in {here}")
    });
}

// ---------------------------------------------------------------------------
// Changing what is on a machine
//
// Delete, rename and new folder. None of them happens here: the daemon owns the
// journal and the kept copies, so an operation the window performed itself
// would be one the history could not show and the user could not put back.
// What lives on this side is the question, and the question is decided in
// `files_view` where a test can read it.
// ---------------------------------------------------------------------------

/// The daemon's file-operations client, or a status line saying why not.
fn files_client(browser: &Rc<Browser>) -> Option<crate::files::FilesClient> {
    let client = browser.files.borrow().clone();
    if client.is_none() {
        browser.status.set_text(
            "No daemon, so there is nothing to record this or keep a copy. Browsing still works.",
        );
    }
    client
}

/// Delete what is selected in `pane`, after asking.
///
/// Four steps: walk the selection, plan it, ask, then send one operation per
/// item. The walk is the same one a transfer uses, so a directory arrives as
/// the files inside it — there is no recursive delete anywhere below this, and
/// that is what makes each file's copy get kept and each removal show up in the
/// queue.
/// Add up what is inside the selected folders, one at a time, and write the
/// totals into their rows.
///
/// One folder at a time rather than one walk over all of them, because the
/// answer wanted is per row — "which of these is the big one" — and a single
/// walk would only give the sum. The status line carries the running total
/// across all of them so a long measurement is visibly getting somewhere.
/// Make the other pane's folder look like this one's — after showing what that
/// would mean and waiting to be told to.
///
/// The direction is *which pane has the keyboard*, and that
/// is the dual-pane rule this window already runs on rather than a second one:
/// F5 sends a selection to the other pane's directory, and this sends the whole
/// folder. Neither is a preference, a setting, or a dropdown — the destination
/// is wherever the other half of the window is looking, which is the property
/// that makes both statable in one sentence (invariant 6).
///
/// Everything after the two walks is decided in `sync`, shown by `sync_dialog`,
/// and run through the ordinary queue. Nothing new moves a byte.
fn sync_folders(pane: &Rc<Pane>) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let other = match pane.side {
        Side::Local => Rc::clone(&browser.remote),
        Side::Remote => Rc::clone(&browser.local),
    };
    let (here, there) = (pane.here(), other.here());
    if here.is_empty() || there.is_empty() {
        browser
            .status
            .set_text("Both panes need to be open before one can be synced to the other.");
        return;
    }
    if browser.queue.borrow().is_none() {
        browser.status.set_text(
            "No transfer daemon, so there is nothing to hand this to. Browsing still works.",
        );
        return;
    }

    // A mirror must see both complete folders as they are now. Filtered
    // or stale pane rows could mark an existing source as absent.
    browser
        .status
        .set_text("Looking at both folders — nothing has happened yet…");

    let way = if other.side == Side::Remote {
        crate::sync::Way::ToRemote
    } else {
        crate::sync::Way::ToLocal
    };
    // Both walks are started before either is awaited, so the round trips
    // overlap: over SFTP a walk is a round trip per directory, and doing them
    // one after the other would double the wait for no reason.
    let walk_here = pane.source.walk(here.clone(), None);
    let walk_there = other.source.walk(there.clone(), None);
    let pane = Rc::clone(pane);
    glib::spawn_future_local(async move {
        let source = match walk_here.await {
            Ok(Ok(found)) => found,
            Ok(Err(reason)) => return fail(&pane, &reason),
            Err(_) => {
                return fail(
                    &pane,
                    "This folder could not be read. Refresh and try again.",
                )
            }
        };
        let destination = match walk_there.await {
            Ok(Ok(found)) => found,
            Ok(Err(reason)) => return fail(&pane, &reason),
            Err(_) => {
                return fail(
                    &pane,
                    "The other folder could not be read. Refresh and try again.",
                )
            }
        };
        if here != pane.here() || there != other.here() {
            return fail(
                &pane,
                "The open folders changed. Start the sync again in the folders you want.",
            );
        }
        let Some(browser) = pane.browser.borrow().upgrade() else {
            return;
        };
        browser.status.set_text("");
        let p = Rc::clone(&pane);
        let o = Rc::clone(&other);
        let (here, there) = (here.clone(), there.clone());
        crate::sync_dialog::ask(&browser.window(), way, source, destination, move |agreed| {
            run_sync(&p, &o, here.clone(), there.clone(), agreed);
        });
    });
}

/// Carry out what the sync dialog was told to.
///
/// In the plan's order, which is the order it has to be: `sync::plan` sorts so a
/// folder is made before anything lands in it and removed only after everything
/// inside it has gone. The queue preserves the order things are put on it, and
/// `SSH_FXP_RMDIR` refuses a directory that still has something in it — so a
/// plan whose order was wrong fails loudly rather than taking the contents with
/// it (invariant 8).
fn run_sync(
    pane: &Rc<Pane>,
    other: &Rc<Pane>,
    here: String,
    there: String,
    agreed: crate::sync_dialog::Agreed,
) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let Some(queue) = browser.queue.borrow().clone() else {
        return;
    };
    let files = browser.files.borrow().clone();
    let uploading = other.side == Side::Remote;
    let side = if uploading { Side::Remote } else { Side::Local };

    let pane = Rc::clone(pane);
    let other = Rc::clone(other);
    glib::spawn_future_local(async move {
        let Some(browser) = pane.browser.borrow().upgrade() else {
            return;
        };
        // The folders first, all of them, before anything is queued — the same
        // ordering `copy_from` uses and for the same reason: the daemon may
        // start the first transfer before the last is enqueued, so a folder
        // created "later in the plan" would be created after the file that
        // needed it had already failed.
        let dirs: Vec<String> = crate::sync::folders_needed(&agreed.steps)
            .iter()
            .map(|rel| child_of(&there, rel))
            .collect();
        if files.is_none()
            && agreed
                .steps
                .iter()
                .any(|s| s.act == crate::sync::Act::Delete)
        {
            return fail(
                &pane,
                "The daemon cannot delete files. Reopen Owlery and review the sync again.",
            );
        }
        if !prepare_folders(&browser, &other, &dirs).await {
            return;
        }
        let total = agreed
            .steps
            .iter()
            .filter(|s| !s.is_dir || s.act == crate::sync::Act::Delete)
            .count();
        let (mut copied, mut deleted) = (0usize, 0usize);
        for step in &agreed.steps {
            let src = child_of(&here, &step.rel);
            let dst = child_of(&there, &step.rel);
            match step.act {
                // Already made above.
                _ if step.is_dir && step.act != crate::sync::Act::Delete => {}
                crate::sync::Act::Copy | crate::sync::Act::Replace => {
                    let rx = queue.transfer(
                        &browser.host,
                        if uploading {
                            Direction::Upload
                        } else {
                            Direction::Download
                        },
                        &src,
                        &dst,
                        Intent::Copy,
                        step.act == crate::sync::Act::Replace,
                    );
                    match rx.await {
                        Ok(Ok(_)) => copied += 1,
                        Ok(Err(reason)) => {
                            return stopped(&browser, Batch::Sync, copied + deleted, total, &reason)
                        }
                        Err(_) => {
                            return stopped(
                                &browser,
                                Batch::Sync,
                                copied + deleted,
                                total,
                                "The daemon did not reply.",
                            )
                        }
                    }
                }
                crate::sync::Act::Delete => {
                    let Some(files) = files.clone() else {
                        return fail(&pane, "the daemon cannot delete without its file interface");
                    };
                    // A directory and a file are two different operations on the
                    // server, and the one that guesses is the one that removes a
                    // directory because a listing raced it.
                    let rx = if step.is_dir {
                        files.remove_dir(side, &browser.host, &dst)
                    } else {
                        files.delete(side, &browser.host, &dst)
                    };
                    match rx.await {
                        Ok(Ok(_)) => deleted += 1,
                        Ok(Err(reason)) => {
                            return stopped(&browser, Batch::Sync, copied + deleted, total, &reason)
                        }
                        Err(_) => {
                            return stopped(
                                &browser,
                                Batch::Sync,
                                copied + deleted,
                                total,
                                "The daemon did not reply.",
                            )
                        }
                    }
                }
            }
        }

        tracing::info!(copied, deleted, dirs = dirs.len(), "queued a sync");
        browser
            .status
            .set_text(&crate::sync::queued_line(copied, deleted, &there));
        // The folders exist now even though nothing has landed in them yet, so
        // show them — an empty new folder that appears only when the transfer
        // ends looks like nothing happened for as long as it takes.
        //
        // Marked `refreshing`, or this listing writes "5 items in /srv/www" over
        // the sentence just above it, and the one thing the user wanted to read
        // — what was actually queued, after agreeing to a list of it — is the
        // one thing they never see. The same trap the remembered-conflict
        // notice fell into, and the same flag out of it.
        if !dirs.is_empty() || deleted > 0 {
            refresh(&other);
        }
    });
}

/// Open the selected remote file in an editor, and send every save back.
///
/// What this function does is small on purpose:
/// decide which file (`edit_view::chosen`), ask the daemon to open a session,
/// and say so. The fetching, the watching and the sending back are the
/// daemon's, which is what makes closing this window mid-edit harmless — the
/// same reason it never transfers a byte itself (invariant 4).
///
/// The editor is *not* launched here. It is launched when the session reaches
/// `ready` on the updates channel, because an editor pointed at a file that is
/// still downloading fires its own "the file changed on disk" prompt within the
/// second.
fn edit_selection(pane: &Rc<Pane>) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let selected: Vec<crate::edit_view::Picked> = pane
        .list
        .selected_rows()
        .iter()
        .filter_map(|row| usize::try_from(row.index()).ok())
        .filter_map(|i| pane.rows.borrow().get(i).cloned())
        .filter(|r| r.kind != Kind::Parent)
        .map(|r| crate::edit_view::Picked {
            name: r.name,
            is_dir: r.kind == Kind::Dir,
        })
        .collect();

    let name = match crate::edit_view::chosen(pane.side == Side::Remote, &selected) {
        Ok(name) => name.to_owned(),
        Err(refusal) => {
            // Logged as well as shown. The sentence goes to the status line for
            // the user; the log line is what lets `scripts/uitest/edit.sh`
            // assert that a refusal actually *happened* rather than that
            // nothing did — a check satisfied by the app doing nothing at all
            // is the one kind this suite exists to avoid.
            tracing::info!(%refusal, "edit refused");
            browser.status.set_text(&refusal.to_string());
            return;
        }
    };
    let Some(client) = browser.edits.borrow().clone() else {
        browser.status.set_text(
            "Editing in place needs the transfer daemon — start it with: \
             systemctl --user start owlery-daemon",
        );
        return;
    };

    let here = pane.here();
    if here.is_empty() {
        return;
    }
    let remote = child_of(&here, &name);
    // Nothing written to the status line. `Begin` announces immediately, so the
    // bar is drawn within milliseconds and says "Fetching site.conf to edit…" —
    // and it is the bar that keeps saying it. A transient "Opening…" here was
    // still on screen long after the file had been opened and saved twice,
    // because nothing that came after it had any reason to clear it.
    let rx = client.begin(&browser.host, &remote);
    let browser = Rc::clone(&browser);
    glib::spawn_future_local(async move {
        match rx.await {
            Ok(Ok((id, _path))) => {
                tracing::info!(id, %remote, "asked the daemon to open a file for editing");
                // This window asked, so this window opens it — see
                // `editors_asked`. The session itself arrives on the updates
                // channel, and `render_edits` launches the editor once it is
                // really on disk.
                browser.editors_asked.borrow_mut().insert(id);
                if let Ok(Ok(open)) = client.list().await {
                    render_edits(&browser, &open);
                }
            }
            Ok(Err(reason)) => browser.status.set_text(&reason),
            Err(_) => browser
                .status
                .set_text("The daemon did not answer about editing that file."),
        }
    });
}

/// React to the daemon's list of open edit sessions.
///
/// Two jobs: launch an editor for anything that has just become ready, and put
/// the most interesting session in the status line. "Most interesting" is the
/// one with something to say — a refusal outranks a save in flight, which
/// outranks a file sitting quietly open — because the status line holds one
/// sentence and the one worth having is the one the user has to act on.
fn render_edits(browser: &Rc<Browser>, open: &[owlery_daemon::service::EditView]) {
    let mut opened = browser.editors_opened.borrow_mut();
    let mut asked = browser.editors_asked.borrow_mut();
    // Forget sessions that have ended, or a file edited, closed and opened
    // again in one window would never get its editor.
    opened.retain(|id| open.iter().any(|s| s.id == *id));
    // Keep pending requests until they launch: a list emitted before Begin's
    // reply may not contain the new id yet. Dropping it here loses the launch.

    for session in open {
        // Only what this window asked for. See `editors_asked`.
        if session.state != "ready" || !asked.contains(&session.id) {
            continue;
        }
        if !opened.insert(session.id) {
            continue;
        }
        // Read here rather than held, and only when there is something to
        // launch: the same rule as the snapshot ceiling and the speed cap in
        // the daemon — somebody who has just corrected a typo in the editor
        // command means it about the file they are opening now.
        let setting = owlery_settings::Settings::current().editor;
        if let Err(reason) = crate::edit::open_in_editor(Path::new(&session.working), &setting) {
            // Put back, so the next change tries again — the commonest cause is
            // a typo in the editor setting, and the user may well have just
            // fixed it.
            opened.remove(&session.id);
            browser.status.set_text(&reason);
            // `continue`, never `return`. Returning here skipped the bar
            // below — so a mistyped editor command left the user with a
            // session holding a working copy, a status line the next event
            // overwrites, and no way to stop it. That is the exact state the
            // bar exists to prevent, arrived at by the commonest mistake there
            // is.
            continue;
        }
        asked.remove(&session.id);
    }
    drop(opened);
    drop(asked);

    draw_edit_bar(browser, open);
}

/// One session, in the shape the pure module reads.
fn as_open(s: &owlery_daemon::service::EditView) -> crate::edit_view::Open {
    crate::edit_view::Open {
        id: s.id,
        host: s.host.clone(),
        remote: s.remote.clone(),
        state: s.state.clone(),
        note: s.note.clone(),
        saves: s.saves,
        unsent: s.unsent,
        kept: s.kept.clone(),
    }
}

/// Redraw the bar naming what is open in an editor.
///
/// Its own bar rather than the status line, and that is what gives the feature
/// an *off*: a session outlives any one sentence, so a status line — which the
/// next thing to happen overwrites — cannot be where "this file is open" lives,
/// nor where the button that closes it goes. `Begin` had a caller and `End` did
/// not until this existed, so a session started by accident kept a working copy
/// and a poll for the life of the daemon.
fn draw_edit_bar(browser: &Rc<Browser>, open: &[owlery_daemon::service::EditView]) {
    let bar = &browser.edit_bar;
    while let Some(child) = bar.first_child() {
        bar.remove(&child);
    }
    let sessions: Vec<crate::edit_view::Open> = open.iter().map(as_open).collect();
    *browser.open_edits.borrow_mut() = sessions.clone();
    let Some(banner) = crate::edit_view::banner(&sessions, &browser.host) else {
        bar.set_visible(false);
        return;
    };

    let words = shell(&[]);
    words.set_spacing(2);
    words.set_hexpand(true);
    words.set_valign(Align::Center);
    let head = text(&banner.headline, &["setting"]);
    head.set_xalign(0.0);
    head.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    head.set_tooltip_text(Some(&banner.headline));
    words.append(&head);
    let detail = text(&banner.detail, &["footnote"]);
    detail.set_xalign(0.0);
    detail.set_tooltip_text(Some(&banner.detail));
    detail.set_wrap(false);
    detail.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    words.append(&detail);
    bar.append(&words);

    if banner.reload {
        let reload = Button::with_label("Open server version");
        reload.set_tooltip_text(Some(
            "Keeps your local edits at their current path and opens a new copy. Ctrl+Alt+E",
        ));
        reload.set_valign(Align::Center);
        reload.connect_clicked(glib::clone!(
            #[weak(rename_to = b)]
            browser,
            move |_| reload_editing(&b)
        ));
        bar.append(&reload);
    }
    let stop = Button::with_label(&banner.stop);
    stop.set_valign(Align::Center);
    stop.connect_clicked(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |_| stop_editing(&b)
    ));
    bar.append(&stop);
    bar.set_visible(true);
}

fn show_remote_copy(browser: &Rc<Browser>) {
    let paths = selected_names(&browser.remote);
    if paths.is_empty() {
        crate::remote_copy::present_saved(&browser.window(), &browser.rt);
        return;
    }
    crate::remote_copy::present(
        &browser.window(),
        &browser.rt,
        &browser.host,
        &browser.remote.here(),
        paths,
    );
}

fn show_automations(browser: &Rc<Browser>) {
    crate::automation::present(
        &browser.window(),
        &browser.rt,
        crate::automation_view::Draft {
            host: browser.host.clone(),
            local_root: browser.local.here(),
            remote_root: browser.remote.here(),
            ..Default::default()
        },
    );
}

/// Reopen from the server without ever writing into an existing editor's file.
fn reload_editing(browser: &Rc<Browser>) {
    let Some(client) = browser.edits.borrow().clone() else {
        return;
    };
    let Some(banner) =
        crate::edit_view::banner(&browser.open_edits.borrow(), &browser.host).filter(|b| b.reload)
    else {
        browser
            .status
            .set_text("No edit session here needs a server version.");
        return;
    };
    let rx = client.reload(banner.id);
    let browser = Rc::clone(browser);
    glib::spawn_future_local(async move {
        match rx.await {
            Ok(Ok((id, _))) => {
                tracing::info!(id, "asked to open the server version; earlier edits kept");
                browser.editors_asked.borrow_mut().insert(id);
                if let Ok(Ok(open)) = client.list().await {
                    render_edits(&browser, &open);
                }
            }
            Ok(Err(reason)) => browser.status.set_text(&reason),
            Err(_) => browser
                .status
                .set_text("The daemon did not answer about opening the server version."),
        }
    });
}

/// End the edit session the bar is naming.
///
/// One path for the button and for Ctrl+Shift+E rather than two, so the two
/// cannot come to mean different things — and the button is now the *second*
/// way in. It was the only way until 2026-09-07, which in a keyboard-first
/// program is a hole: Ctrl+E starts a session that could then only be ended
/// with a mouse. Driving the real window is what found it; nothing about the
/// code says so.
///
/// Which session is `edit_view::banner`'s answer, which is the one on screen —
/// so the key and the button always act on the thing the user is looking at,
/// including the ordering that puts a refusal ahead of a file sitting quietly
/// open.
fn stop_editing(browser: &Rc<Browser>) {
    let Some(client) = browser.edits.borrow().clone() else {
        return;
    };
    let open = browser.open_edits.borrow().clone();
    let Some(banner) = crate::edit_view::banner(&open, &browser.host) else {
        browser.status.set_text(&shortcut_hint(
            browser,
            keymap::Action::EditInPlace,
            "Nothing here is open in an editor. Edit the selected file",
        ));
        return;
    };
    // Read now, while the session is still listed: after `End` the daemon has
    // forgotten it, and a sentence that had to say "stopped editing <what>"
    // would be reporting on a file it could no longer name.
    let name = open
        .iter()
        .find(|s| s.id == banner.id)
        .map_or_else(String::new, |s| s.name().to_owned());
    let rx = client.end(banner.id);
    let browser = Rc::clone(browser);
    glib::spawn_future_local(async move {
        match rx.await {
            Ok(Ok(kept)) => {
                tracing::info!(name, kept = %kept, "stopped editing");
                browser
                    .status
                    .set_text(&crate::edit_view::ended(&name, &kept));
            }
            Ok(Err(reason)) => browser.status.set_text(&reason),
            Err(_) => browser
                .status
                .set_text("The daemon did not answer about stopping that edit."),
        }
    });
}

fn measure_selection(pane: &Rc<Pane>) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let selected: Vec<Row> = pane
        .list
        .selected_rows()
        .iter()
        .filter_map(|row| usize::try_from(row.index()).ok())
        .filter_map(|i| pane.rows.borrow().get(i).cloned())
        .filter(|r| r.kind != Kind::Parent)
        .collect();
    let names = measure::candidates(&selected);
    if names.is_empty() {
        browser
            .status
            .set_text(measure::nothing_to_measure(selected.len()));
        return;
    }
    let here = pane.here();
    if here.is_empty() {
        return;
    }
    if pane.measuring.borrow().is_some() {
        browser
            .status
            .set_text("Still measuring — Esc stops it, then try again.");
        return;
    }

    let stop = Arc::new(AtomicBool::new(false));
    *pane.measuring.borrow_mut() = Some(Arc::clone(&stop));
    browser
        .status
        .set_text(&measure::progress_line(&names[0], Tally::default()));

    let pane = Rc::clone(pane);
    glib::spawn_future_local(async move {
        let mut total = Tally::default();
        let mut worst: Option<Halt> = None;
        for name in &names {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let done = pane.source.measure(
                here.clone(),
                vec![name.clone()],
                Watch::reporting(Arc::clone(&stop), tx),
            );
            // Progress and the final answer, on one loop: the reporter's
            // channel closes when the walk drops its sender, which is the
            // moment the oneshot is about to answer.
            let (base, done) = (total, done);
            tokio::pin!(done);
            let outcome = loop {
                tokio::select! {
                    Some(so_far) = rx.recv() => {
                        if let Some(browser) = pane.browser.borrow().upgrade() {
                            browser.status.set_text(&measure::progress_line(name, base.plus(so_far)));
                        }
                    }
                    result = &mut done => break result,
                }
            };
            let (tally, halt) = match outcome {
                Ok(Ok(measured)) => measured,
                Ok(Err(reason)) => {
                    *pane.measuring.borrow_mut() = None;
                    return fail(&pane, &reason);
                }
                Err(_) => {
                    *pane.measuring.borrow_mut() = None;
                    return fail(&pane, "the measurement did not finish");
                }
            };
            total = total.plus(tally);
            pane.measured
                .borrow_mut()
                .insert(name.clone(), measure::cell(tally.bytes, halt.clone()));
            draw(&pane);
            let stopped = matches!(halt, Some(Halt::Stopped));
            if halt.is_some() {
                worst = halt;
            }
            if stopped {
                break;
            }
        }
        *pane.measuring.borrow_mut() = None;
        // Logged like every other thing a uitest has to wait for: the status
        // line is pixels, and this is the same fact as text.
        tracing::info!(
            files = total.files,
            dirs = total.dirs,
            bytes = total.bytes,
            halted = ?worst,
            "measured"
        );
        if let Some(browser) = pane.browser.borrow().upgrade() {
            browser
                .status
                .set_text(&measure::result_line(&names, total, worst));
        }
    });
}

/// Ask the measurement running in this pane, if any, to stop. Returns whether
/// there was one — so Escape can tell "stopped it" from "nothing to stop".
fn stop_measuring(pane: &Rc<Pane>) -> bool {
    let Some(stop) = pane.measuring.borrow().clone() else {
        return false;
    };
    stop.store(true, Ordering::Relaxed);
    if let Some(browser) = pane.browser.borrow().upgrade() {
        browser.status.set_text("Stopping the measurement…");
    }
    true
}

fn delete_selection(pane: &Rc<Pane>) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let names = selected_names(pane);
    if names.is_empty() {
        browser
            .status
            .set_text("Select the files or folders to delete first.");
        return;
    }
    if files_client(&browser).is_none() {
        return;
    }

    let here = pane.here();
    if here.is_empty() {
        return;
    }
    browser.status.set_text(&format!(
        "Looking at {}…",
        if names.len() == 1 {
            names[0].clone()
        } else {
            format!("{} items", names.len())
        }
    ));

    let walk = pane.source.walk(here.clone(), Some(names));
    let pane = Rc::clone(pane);
    glib::spawn_future_local(async move {
        let found = match walk.await {
            Ok(Ok(found)) => found,
            Ok(Err(reason)) => return fail(&pane, &reason),
            Err(_) => return fail(&pane, "the walk did not finish"),
        };

        if pane.here() != here {
            return fail(
                &pane,
                "The folder changed. Select the items to delete again.",
            );
        }
        // Read now, not at startup: someone who has just set the ceiling to
        // zero has decided something about the delete they are looking at.
        let limit = owlery_settings::Settings::current().keep_replaced_bytes();
        let plan = files_view::delete_plan(&here, &found, limit);
        if plan.is_empty() {
            if let Some(browser) = pane.browser.borrow().upgrade() {
                browser.status.set_text("Nothing to delete.");
            }
            return;
        }

        let Some(browser) = pane.browser.borrow().upgrade() else {
            return;
        };
        let question = files_view::confirm(&plan, &here, limit);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = std::cell::RefCell::new(Some(tx));
        crate::confirm::ask(&browser.window(), &question, &plan.unkeepable, move |yes| {
            if let Some(tx) = tx.borrow_mut().take() {
                let _ = tx.send(yes);
            }
        });
        // A closed dialog is a refusal, not a delete.
        if !rx.await.unwrap_or(false) {
            browser.status.set_text("Nothing was deleted.");
            return;
        }

        let Some(client) = files_client(&browser) else {
            return;
        };
        let side = pane.side;
        let host = browser.host.clone();

        // Files first, then directories deepest-first — the order the plan is
        // already in. A directory removal that arrives before its contents are
        // gone is refused by the server, which is the check that makes this
        // order worth keeping rather than a comment.
        let requests = plan
            .files
            .iter()
            .map(|path| client.delete(side, &host, path))
            .chain(
                plan.dirs
                    .iter()
                    .map(|path| client.remove_dir(side, &host, path)),
            );
        let sent = match submit(requests).await {
            Ok(sent) => sent,
            Err((done, reason)) => {
                let batch = match side {
                    Side::Local => Batch::LocalDelete,
                    Side::Remote => Batch::RemoteDelete,
                };
                return stopped(&browser, batch, done, plan.len(), &reason);
            }
        };

        tracing::info!(sent, ?side, "asked the daemon to delete");
        browser.status.set_text(&format!(
            "{} {}. History shows what was kept.",
            if side == Side::Local {
                "Deleted"
            } else {
                "Queued deletion of"
            },
            if sent == 1 {
                "1 item".to_owned()
            } else {
                format!("{sent} items")
            }
        ));
        // The local side finishes inline, so the pane is already stale. The
        // remote side is queued and will refresh when the jobs land, but
        // re-listing now costs one round trip and stops the rows the user just
        // deleted from sitting there looking undeleted.
        refresh(&pane);
    });
}

/// Rename the one selected row.
///
/// One, deliberately: renaming forty files needs a pattern, and a dialog that
/// silently renamed only the first of a selection would be worse than one that
/// says it wants a single row.
fn rename_selected(pane: &Rc<Pane>) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let names = selected_names(pane);
    let [name] = names.as_slice() else {
        browser.status.set_text(if names.is_empty() {
            "Select something first — then F2 renames it."
        } else {
            "Rename works on one thing at a time."
        });
        return;
    };
    let Some(client) = files_client(&browser) else {
        return;
    };

    let here = pane.here();
    let from = child_of(&here, name);
    let side = pane.side;
    let host = browser.host.clone();
    let pane = Rc::clone(pane);
    let b = Rc::clone(&browser);

    crate::name_prompt::ask(
        &browser.window(),
        crate::name_prompt::Purpose::Rename,
        name,
        &here,
        move |new_name| {
            let to = files_view::rename_target(&from, &new_name);
            let (client, host, from) = (client.clone(), host.clone(), from.clone());
            let pane = Rc::clone(&pane);
            let browser = Rc::clone(&b);
            glib::spawn_future_local(async move {
                match client.rename(side, &host, &from, &to).await {
                    Ok(Ok(0)) => {
                        browser.status.set_text(&format!("Renamed to {new_name}."));
                        refresh(&pane);
                    }
                    Ok(Ok(_)) => browser
                        .status
                        .set_text(&format!("Queued rename to {new_name}.")),
                    // The daemon refuses a name that is taken rather than
                    // replacing what is there. That refusal is the feature, so
                    // it is reported as an answer and not as a crash.
                    Ok(Err(reason)) => fail(&pane, &reason),
                    Err(_) => fail(&pane, "the daemon did not answer"),
                }
            });
        },
    );
}

/// Make a folder in the directory this pane is showing.
fn new_folder(pane: &Rc<Pane>) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let Some(client) = files_client(&browser) else {
        return;
    };
    let here = pane.here();
    if here.is_empty() {
        return;
    }
    let side = pane.side;
    let host = browser.host.clone();
    let pane = Rc::clone(pane);
    let b = Rc::clone(&browser);

    let shown = here.clone();
    crate::name_prompt::ask(
        &browser.window(),
        crate::name_prompt::Purpose::NewFolder,
        "",
        &shown,
        move |name| {
            let path = child_of(&here, &name);
            let (client, host) = (client.clone(), host.clone());
            let pane = Rc::clone(&pane);
            let browser = Rc::clone(&b);
            glib::spawn_future_local(async move {
                match client.make_dir(side, &host, &path).await {
                    Ok(Ok(0)) => {
                        browser.status.set_text(&format!("Created {name}."));
                        refresh(&pane);
                    }
                    Ok(Ok(_)) => browser
                        .status
                        .set_text(&format!("Queued creation of {name}.")),
                    Ok(Err(reason)) => fail(&pane, &reason),
                    Err(_) => fail(&pane, "the daemon did not answer"),
                }
            });
        },
    );
}

// ---------------------------------------------------------------------------
// Transfers
// ---------------------------------------------------------------------------

/// F5, or the pane's copy button: send everything selected to the other pane.
fn copy_selection(pane: &Rc<Pane>) {
    send_selection(pane, false);
}

/// F6: the same thing, and the original does not stay.
fn move_selection(pane: &Rc<Pane>) {
    send_selection(pane, true);
}

fn send_selection(pane: &Rc<Pane>, moving: bool) {
    // The `..` row is navigation, not a thing to copy — see `selected_names`.
    let names = selected_names(pane);

    if names.is_empty() {
        if let Some(browser) = pane.browser.borrow().upgrade() {
            browser.status.set_text(if moving {
                "Select something first — then F6 moves it to the other pane."
            } else {
                "Select something first — then F5 sends it to the other pane."
            });
        }
        return;
    }
    copy_names(pane, names, moving);
}

/// Send `names` from `pane` to the other pane's directory.
///
/// The dual-pane contract, and the reason both directions behave identically:
/// the destination is never a preference or a setting, it is wherever the other
/// half of the window is looking.
///
/// Four steps, in this order and no other: walk the selection, plan it, make the
/// destination directories, enqueue the files. The directories have to exist
/// before the jobs are queued, because the daemon may start the first one before
/// the last is enqueued.
fn copy_names(pane: &Rc<Pane>, names: Vec<String>, moving: bool) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let other = match pane.side {
        Side::Local => Rc::clone(&browser.remote),
        Side::Remote => Rc::clone(&browser.local),
    };
    let here = pane.here();
    copy_from(pane, here, names, other, moving);
}

/// Send `names`, found in `src_dir`, from `pane` to `dest`.
///
/// `src_dir` is a parameter rather than `pane.here()` because a drop from
/// another application names files wherever they happen to live, which is
/// usually not the directory the pane is showing. Everything else — the plan,
/// the conflict question, the direction — follows from which pane is the
/// destination, so both entry points behave identically.
///
/// Four steps, in this order and no other: walk the selection, plan it, make the
/// destination directories, enqueue the files. The directories have to exist
/// before the jobs are queued, because the daemon may start the first one before
/// the last is enqueued.
fn copy_from(pane: &Rc<Pane>, src_dir: String, names: Vec<String>, dest: Rc<Pane>, moving: bool) {
    let Some(browser) = pane.browser.borrow().upgrade() else {
        return;
    };
    let Some(client) = browser.queue.borrow().clone() else {
        browser.status.set_text(
            "No transfer daemon, so there is nothing to hand this to. Browsing still works.",
        );
        return;
    };

    let dst_dir = dest.here();
    if src_dir.is_empty() || dst_dir.is_empty() {
        browser
            .status
            .set_text("Both panes need to be open before anything can go between them.");
        return;
    }
    // Which way the bytes go is decided by the *destination*, not by which pane
    // the gesture started in — a drop from another application has no source
    // pane at all.
    let uploading = dest.side == Side::Remote;
    let other = dest;
    browser.status.set_text(&format!(
        "Looking at {}…",
        if names.len() == 1 {
            names[0].clone()
        } else {
            format!("{} items", names.len())
        }
    ));

    let walk = pane.source.walk(src_dir.clone(), Some(names));
    let pane = Rc::clone(pane);
    glib::spawn_future_local(async move {
        let found = match walk.await {
            Ok(Ok(found)) => found,
            Ok(Err(reason)) => return fail(&pane, &reason),
            Err(_) => return fail(&pane, "the walk did not finish"),
        };

        let plan = transfer_plan::plan(&src_dir, &dst_dir, &found);
        if plan.is_empty() {
            if let Some(browser) = pane.browser.borrow().upgrade() {
                browser.status.set_text(&transfer_plan::summary(&plan));
            }
            return;
        }
        // Said before it happens: one row can expand to four thousand files, and
        // a queue that fills up with no moment where anyone said so reads as a
        // bug rather than as obedience.
        if let Some(browser) = pane.browser.borrow().upgrade() {
            browser
                .status
                .set_text(&format!("Copying {}…", transfer_plan::summary(&plan)));
        }

        // Ask before replacing anything. Checked *before* the directories are
        // made, so a cancelled transfer leaves the destination exactly as it
        // was rather than littered with empty folders.
        let check = transfer_plan::DestinationCheck::new(&dst_dir, &plan);
        let existing = match other.source.existing(check).await {
            Ok(Ok(found)) => found,
            Ok(Err(reason)) => {
                return fail(
                    &pane,
                    &format!("{reason} Nothing was queued. Check the destination and try again."),
                )
            }
            Err(_) => {
                return fail(
                    &pane,
                    "Could not check the destination. Nothing was queued. Reconnect and try again.",
                )
            }
        };
        let taken: BTreeSet<String> = existing.keys().cloned().collect();
        let split = transfer_plan::split(&plan.files, &taken);

        // What each clash would replace, in words, so "already exists" is a
        // question the user can actually answer. Built here because this is the
        // only place that holds both halves: the walk knows what is coming, and
        // `existing` has just been told what is there.
        let incoming = transfer_plan::incoming(&dst_dir, &found);
        let comparisons: BTreeMap<String, String> = split
            .clashing
            .iter()
            .filter_map(|(_, dst)| {
                let there = existing.get(dst)?;
                let here = incoming.get(dst)?;
                Some((dst.clone(), transfer_plan::comparison_line(*here, *there)))
            })
            .collect();

        // What the status line says once the batch is queued. Normally the
        // count; when a remembered answer decided the clashes, that fact
        // comes first — see `conflict_view::applied_line` for why it is said
        // every time.
        let mut applied: Option<String> = None;
        let files = if split.clashing.is_empty() {
            split.fresh
        } else {
            let Some(browser) = pane.browser.borrow().upgrade() else {
                return;
            };
            // Read now, not at startup: somebody who has just told the dialog
            // to stop asking means it about the transfer they are doing.
            let default = owlery_settings::Settings::current().conflict_default(uploading);
            let choice = match crate::conflict_view::standing(default) {
                Some(choice) => {
                    tracing::info!(
                        ?default,
                        uploading,
                        clashes = split.clashing.len(),
                        "conflict answer applied without asking"
                    );
                    applied = crate::conflict_view::applied_line(
                        default,
                        split.clashing.len(),
                        uploading,
                    );
                    choice
                }
                None => {
                    let question = transfer_plan::conflict(&split.clashing, plan.files.len());
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let tx = std::cell::RefCell::new(Some(tx));
                    conflict::ask(
                        &browser.window(),
                        &question,
                        &split.clashing,
                        &comparisons,
                        &crate::conflict_view::remember_label(uploading),
                        move |choice, remember| {
                            if let Some(tx) = tx.borrow_mut().take() {
                                let _ = tx.send((choice, remember));
                            }
                        },
                    );
                    let (choice, remember) = rx.await.unwrap_or((conflict::Choice::Cancel, false));
                    if remember {
                        remember_conflict_answer(&choice, uploading);
                    }
                    choice
                }
            };
            match choice {
                conflict::Choice::Skip => split.fresh,
                conflict::Choice::Replace => plan.files.clone(),
                conflict::Choice::Each(replace) => transfer_plan::chosen(&split, &replace),
                conflict::Choice::KeepBoth => transfer_plan::kept_both(&split, &taken),
                conflict::Choice::Cancel => {
                    browser.status.set_text("Nothing was transferred.");
                    return;
                }
            }
        };

        let Some(browser) = pane.browser.borrow().upgrade() else {
            return;
        };
        if other.browser.borrow().upgrade().is_none() {
            return;
        }
        let new_dirs: Vec<_> = plan
            .dirs
            .iter()
            .filter(|d| !taken.contains(*d))
            .cloned()
            .collect();
        if files.is_empty() && new_dirs.is_empty() && !(moving && plan.files.is_empty()) {
            browser
                .status
                .set_text("Everything selected was already there. Nothing was transferred.");
            return;
        }
        if !prepare_folders(&browser, &other, &new_dirs).await {
            return;
        }
        let direction = if uploading {
            Direction::Upload
        } else {
            Direction::Download
        };
        let intent = if moving { Intent::Move } else { Intent::Copy };
        let transfers = files.iter().map(|(src, dst)| {
            client.transfer(
                &browser.host,
                direction,
                src,
                dst,
                intent,
                taken.contains(dst),
            )
        });
        // A skipped file is staying at the source. Do not schedule removal
        // of folders which the user has just decided to keep populated.
        let mut emptied = if moving && files.len() == plan.files.len() {
            files_view::delete_plan(&src_dir, &found, 0).dirs
        } else {
            Vec::new()
        };
        emptied.retain(|d| d != &src_dir);
        let side = if uploading { "local" } else { "remote" };
        let removals = emptied
            .iter()
            .map(|d| client.remove_dir_after(side, &browser.host, d));
        if let Err((done, reason)) = submit(transfers.chain(removals)).await {
            let batch = if moving { Batch::Move } else { Batch::Copy };
            return stopped(&browser, batch, done, files.len() + emptied.len(), &reason);
        }
        let queued = files.len();

        tracing::info!(queued, dirs = plan.dirs.len(), moving, "queued a copy");
        let files = if queued == 1 { "file" } else { "files" };
        browser.status.set_text(&match applied {
            Some(line) => line,
            None if queued == 0 => {
                let count = plan.dirs.len();
                let what = if count == 1 { "folder" } else { "folders" };
                let verb = if moving {
                    "Queued the move of"
                } else {
                    "Created"
                };
                format!("{verb} {count} {what} in {dst_dir}")
            }
            None => format!(
                "Queued {queued} {files} {} {dst_dir}",
                if moving { "→ (moving) →" } else { "→" }
            ),
        });
        // The destination pane will not refresh until the jobs land, but the
        // folders exist now — so show them, or an empty new folder looks like
        // nothing happened for as long as the transfer takes.
        if !plan.dirs.is_empty() {
            refresh(&other);
        }
        // The source pane changes too when things are moving out of it, and it
        // is the pane the user is looking at. It re-lists as the jobs land, but
        // showing it now stops the rows they just moved from sitting there
        // looking untouched.
        if moving {
            refresh(&pane);
        }
    });
}

/// Redraw the bar that offers to send the inbox's files here.
fn draw_inbox_bar(browser: &Rc<Browser>) {
    let bar = &browser.inbox_bar;
    while let Some(child) = bar.first_child() {
        bar.remove(&child);
    }
    let waiting = crate::inbox::waiting();
    let here = browser.remote.here();
    let destination = (!here.is_empty()).then_some(here.as_str());
    let Some(banner) = crate::inbox::banner(&waiting, destination) else {
        bar.set_visible(false);
        return;
    };
    let words = shell(&[]);
    words.set_spacing(2);
    words.set_hexpand(true);
    words.set_valign(Align::Center);
    let head = text(&banner.headline, &["setting"]);
    head.set_xalign(0.0);
    words.append(&head);
    let detail = text(&banner.detail, &["footnote"]);
    detail.set_xalign(0.0);
    detail.set_wrap(false);
    detail.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    words.append(&detail);
    bar.append(&words);
    let forget = Button::with_label("Forget them");
    forget.set_valign(Align::Center);
    forget.connect_clicked(|_| {
        crate::inbox::take();
    });
    bar.append(&forget);
    if let Some(label) = banner.send {
        let send = Button::with_label(&label);
        send.add_css_class("suggested");
        send.set_valign(Align::Center);
        send.connect_clicked(glib::clone!(
            #[weak(rename_to = b)]
            browser,
            move |_| send_inbox(&b)
        ));
        bar.append(&send);
    }
    bar.set_visible(true);
}

/// Send everything in the inbox to the remote pane's folder.
///
/// Grouped by the directory each file came from, one copy per group, exactly
/// as a drop from a file manager is — from here on it *is* that drop, with
/// the same walk, the same conflict question and the same queue.
fn send_inbox(browser: &Rc<Browser>) {
    if send_local_paths(browser, &crate::inbox::waiting()) {
        crate::inbox::take();
    }
}

/// Something landed on this session's tab button.
fn dropped_on_tab(browser: &Rc<Browser>, dropped: crate::tabs::Dropped) -> bool {
    tracing::info!(tab = browser.tab_id, "dropped on a tab");
    match dropped {
        crate::tabs::Dropped::Files(list) => drop_files(browser, &list),
        crate::tabs::Dropped::Ours(payload) => {
            let Some(dragged) = drag::decode(&payload) else {
                return false;
            };
            let verdict = drag::onto_tab(&dragged, browser.tab_id);
            if let Some(why) = verdict.refusal() {
                browser.status.set_text(why);
                return false;
            }
            let drag::TabDrop::SendLocal { from_tab, names } = verdict else {
                return false;
            };
            // The names are relative to the *source* tab's local folder, and
            // only that tab knows which folder that is.
            let Some(source) = live().into_iter().find(|b| b.tab_id == from_tab) else {
                browser
                    .status
                    .set_text("The tab those files came from has gone.");
                return false;
            };
            if source.local.folder_id.get() != dragged.folder {
                browser
                    .status
                    .set_text("The source folder changed. Select the files and drag them again.");
                return false;
            }
            // The other tab supplies a local path, never the server identity.
            copy_from(
                &browser.local,
                source.local.here(),
                names,
                Rc::clone(&browser.remote),
                false,
            );
            true
        }
    }
}

/// Write a conflict answer into the settings as the standing one for this
/// direction.
///
/// Through the settings file rather than a flag in the window, so the rule
/// outlives the session and shows up on the settings screen where it can be
/// undone — a rule that lived only in memory would be one the user could not
/// find the morning after.
fn remember_conflict_answer(choice: &conflict::Choice, uploading: bool) {
    let Some(default) = crate::conflict_view::remembered_as(choice) else {
        return;
    };
    let Some(path) = owlery_settings::Settings::path() else {
        return;
    };
    let (mut settings, problem) = owlery_settings::Settings::load(&path);
    if problem.is_some() || settings.read_only() {
        // The settings screen already says the file is unreadable; the
        // answer still applies to this batch, only the remembering is lost.
        tracing::warn!("settings file unreadable; the conflict answer was used but not saved");
        return;
    }
    if uploading {
        settings.conflict_upload = default;
    } else {
        settings.conflict_download = default;
    }
    if let Err(e) = settings.save(&path) {
        tracing::warn!(error = %e, "could not save the conflict answer");
    } else {
        tracing::info!(?default, uploading, "conflict answer remembered");
    }
}

// ---------------------------------------------------------------------------
// The queue panel
// ---------------------------------------------------------------------------

/// Always present, never behind a menu — a hidden queue is the recurring
/// Transmit complaint, and what makes a slow transfer
/// indistinguishable from a dead one.
fn queue_panel(browser: &Rc<Browser>) -> GBox {
    let panel = shell(&["queue-panel"]);

    let head = shell(&["queue-head"]);
    head.set_orientation(Orientation::Horizontal);
    head.set_spacing(10);
    let title = text("TRANSFERS", &["section-label"]);
    title.set_valign(Align::Center);
    head.append(&title);

    // One panel, two questions. History is not a separate screen because the
    // thing a user wants to undo is almost always the thing they just watched
    // finish, and making them navigate away from it to reach the undo is
    // making them navigate away from it.
    browser.history_toggle.add_css_class("small");
    browser.history_toggle.set_valign(Align::Center);
    browser.history_toggle.set_tooltip_text(Some(&shortcut_hint(
        browser,
        keymap::Action::TogglePanel,
        "Switch between transfers and history",
    )));
    let heading = title.clone();
    browser.history_toggle.connect_clicked(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |button| {
            let showing = !b.showing_history.get();
            b.showing_history.set(showing);
            button.set_label(if showing { "Transfers" } else { "History" });
            heading.set_text(if showing { "HISTORY" } else { "TRANSFERS" });
            b.panel_scroller.set_child(Some(if showing {
                &b.history_list
            } else {
                &b.queue_list
            }));
            b.cancel_armed.set(false);
            b.cancel_all_button.set_label("Cancel all");
            // Only the queue's buttons make sense over the queue. Restored from the
            // remembered queue state, not from the buttons' own visibility: reading
            // `is_visible()` after hiding them always answers false, so switching
            // back left them hidden until the next queue change — which on an idle
            // queue never comes.
            b.clear_button
                .set_visible(!showing && b.queue_clearable.get());
            b.cancel_all_button
                .set_visible(!showing && b.queue_has_pending.get());
            if showing {
                // Park the keyboard on a harmless control while the
                // journal is in flight. The user may move on meanwhile.
                b.history_toggle.grab_focus();
                refresh_history(&b, true);
            } else {
                b.history_focus.set(false);
                if !focus_queue_of(&b) {
                    focus_pane(&b, Side::Local);
                }
            }
        }
    ));
    head.append(&browser.history_toggle);
    let automation = Button::from_icon_name("appointment-soon-symbolic");
    automation.add_css_class("small");
    crate::window::describe_icon(&automation, "Scheduled and watched sync");
    automation.set_valign(Align::Center);
    automation.connect_clicked(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |_| show_automations(&b)
    ));
    head.append(&automation);
    for (icon, tip, action) in [
        (
            "network-server-symbolic",
            "Copy selected server files to another site (Ctrl+Shift+R)",
            0,
        ),
        (
            "system-users-symbolic",
            "Agent access and approvals (Ctrl+Shift+A)",
            1,
        ),
        (
            "document-open-recent-symbolic",
            "Review agent activity (Ctrl+Alt+H)",
            2,
        ),
    ] {
        let button = Button::from_icon_name(icon);
        button.add_css_class("small");
        crate::window::describe_icon(&button, tip);
        button.connect_clicked(glib::clone!(
            #[weak(rename_to = b)]
            browser,
            move |_| match action {
                0 => show_remote_copy(&b),
                1 => crate::agent_bridge::present(&b.window(), &b.rt),
                _ => crate::agent_review::present(&b.window(), &b.rt),
            }
        ));
        head.append(&button);
    }

    // Window-level, not per-pane: "move together" is a statement about the
    // pair, and a toggle on each pane would invite the question of what it
    // means when they disagree.
    let sync = browser.sync_button.clone();
    sync.set_icon_name("emblem-synchronizing-symbolic");
    sync.add_css_class("small");
    sync.set_valign(Align::Center);
    crate::window::describe_icon(
        &sync,
        "Move both panes together: stepping into a folder steps into the \
         other pane's folder of the same name",
    );
    sync.connect_toggled(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |t| {
            b.sync_browsing.set(t.is_active());
            b.status.set_text(if t.is_active() {
                "The panes will move together."
            } else {
                "The panes move independently."
            });
        }
    ));
    head.append(&sync);

    let compare = browser.compare_button.clone();
    compare.set_icon_name("view-dual-symbolic");
    compare.add_css_class("small");
    compare.set_valign(Align::Center);
    crate::window::describe_icon(
        &compare,
        "Mark what differs between the two panes. Rows that match are left \
         unmarked, so the ones that do not stand out",
    );
    compare.connect_toggled(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |t| {
            b.compare_marks.set(t.is_active());
            // Both panes, because a comparison shown on one side only is half an
            // answer — and the two halves come from one `Comparison`, flipped, so
            // they cannot disagree about the same file.
            draw(&b.local);
            draw(&b.remote);
        }
    ));
    head.append(&compare);

    browser.queue_summary.set_hexpand(true);
    browser.queue_summary.set_valign(Align::Center);
    head.append(&browser.queue_summary);

    // Right of the summary and left of the buttons, which is where the design puts
    // it: the counts read as a sentence and the speed reads as an instrument, so
    // they are two labels rather than one string.
    browser.queue_throughput.set_valign(Align::Center);
    browser.queue_throughput.set_visible(false);
    // A speed is one token and must stay on one line. `text()` wraps by
    // default, and squeezed between a summary that expands and the buttons it
    // broke "125 MB/s" across two lines — which also made the whole head taller
    // the moment a transfer started, so the panel jumped as work began.
    browser.queue_throughput.set_wrap(false);
    head.append(&browser.queue_throughput);

    browser.clear_button.add_css_class("small");
    browser.clear_button.set_valign(Align::Center);
    browser.clear_button.set_visible(false);
    browser.clear_button.connect_clicked(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |_| {
            if let Some(client) = b.queue.borrow().as_ref() {
                queue_reply(&b, client.clear_finished());
            }
        }
    ));
    browser.cancel_all_button.add_css_class("small");
    browser.cancel_all_button.add_css_class("danger");
    browser.cancel_all_button.set_valign(Align::Center);
    browser.cancel_all_button.set_visible(false);
    let cancel_focus = gtk4::EventControllerFocus::new();
    let weak = Rc::downgrade(browser);
    cancel_focus.connect_leave(move |_| {
        // A seat or window activation change can emit leave without
        // changing the focused widget. Let GTK finish the focus change.
        let weak = weak.clone();
        glib::idle_add_local_once(move || {
            let Some(b) = weak.upgrade() else { return };
            if !b.cancel_all_button.is_focus() && b.cancel_armed.replace(false) {
                b.cancel_all_button.set_label("Cancel all");
                draw_hints(&b);
            }
        });
    });
    browser.cancel_all_button.add_controller(cancel_focus);
    let confirmation = gtk4::EventControllerKey::new();
    confirmation.connect_key_pressed(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |_, key, _, state| {
            if b.cancel_armed.get() && key == gtk4::gdk::Key::Escape && Mods::of(state).bare() {
                b.cancel_armed.set(false);
                b.cancel_all_button.set_label("Cancel all");
                if !focus_queue_of(&b) {
                    b.history_toggle.grab_focus();
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    ));
    browser.cancel_all_button.add_controller(confirmation);
    browser.cancel_all_button.connect_clicked(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |button| {
            if b.cancel_armed.replace(true) {
                b.cancel_armed.set(false);
                button.set_label("Cancel all");
                if let Some(client) = b.queue.borrow().as_ref() {
                    queue_reply(&b, client.cancel_all());
                }
            } else {
                // Says what it will do and how much of it, because "all" is exactly
                // the word a user has not counted.
                let n = b.queue_pending.get();
                let t = if n == 1 { "transfer" } else { "transfers" };
                button.set_label(&format!("Really cancel {n} {t}?"));
                button.grab_focus();
            }
            draw_hints(&b);
        }
    ));
    head.append(&browser.cancel_all_button);
    head.append(&browser.clear_button);
    panel.append(&head);

    // Capped and scrollable: a queue of two hundred files must not push the
    // listings off screen, and the listings are what the user is steering with.
    // The panel's one scroller, held on `Browser` so the History toggle can swap
    // which list is inside it. A second `ScrolledWindow::new()` here was the bug:
    // the toggle changed the heading and swapped a widget that was not on screen.
    let scroller = browser.panel_scroller.clone();
    shape_panel_scroller(&scroller);
    browser.queue_list.set_selection_mode(SelectionMode::Single);
    browser.queue_list.add_css_class("queue-rows");

    // Enter does the safe thing to the selected job, Delete removes it. Two
    // keys, both conventional, and the split matters: the key pressed by reflex
    // must never be the one that deletes.
    deliberate_activation(&browser.queue_list);
    browser.queue_list.connect_row_activated(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |_, row| {
            if let Some((id, state)) = job_at(&b, row.index()) {
                if let Some(action) = queue_view::primary_action(&state) {
                    act(&b, id, action);
                }
            }
        }
    ));
    let keys = gtk4::EventControllerKey::new();
    keys.connect_key_pressed(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        #[upgrade_or]
        gtk4::glib::Propagation::Proceed,
        move |_, key, _, state| {
            let mods = Mods::of(state);
            let (plain, shift) = (mods.plain(), mods.shift);
            if plain && matches!(key, gtk4::gdk::Key::Tab | gtk4::gdk::Key::ISO_Left_Tab) {
                step(&b, Stop::Queue, !shift);
                return glib::Propagation::Stop;
            }
            let action = b.keymap.borrow().pressed(keymap::Scope::Panel, key, state);
            match action {
                Some(keymap::Action::CancelJob) => {
                    if let Some((id, job)) = b
                        .queue_list
                        .selected_row()
                        .and_then(|row| job_at(&b, row.index()))
                    {
                        if job.can_remove() {
                            act(&b, id, queue_view::JobAction::Cancel);
                        }
                    }
                    return glib::Propagation::Stop;
                }
                Some(keymap::Action::CancelAll) if b.cancel_all_button.is_visible() => {
                    // Holding a shortcut must never confirm its own prompt.
                    if !b.cancel_armed.get() {
                        b.cancel_all_button.emit_clicked();
                    }
                    b.cancel_all_button.grab_focus();
                    return glib::Propagation::Stop;
                }
                _ => {}
            }
            glib::Propagation::Proceed
        }
    ));
    browser.queue_list.add_controller(keys);

    browser
        .history_list
        .set_selection_mode(SelectionMode::Single);
    browser.history_list.add_css_class("queue-rows");
    // Enter undoes the selected operation, where there is something to put back.
    // Nothing else: this list is a record, and the only action it offers is the
    // one that reverses a line of it.
    deliberate_activation(&browser.history_list);
    browser.history_list.connect_row_activated(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |_, row| {
            if let Some(id) = history_at(&b, row.index()) {
                undo_operation(&b, id);
            }
        }
    ));
    let keys = gtk4::EventControllerKey::new();
    keys.connect_key_pressed(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        #[upgrade_or]
        gtk4::glib::Propagation::Proceed,
        move |_, key, _, state| {
            if b.keymap.borrow().pressed(keymap::Scope::Panel, key, state)
                == Some(keymap::Action::FileVersions)
            {
                if let Some(row) = b.history_list.selected_row() {
                    if let Some(op) = b
                        .history_operations
                        .borrow()
                        .get(row.index().max(0) as usize)
                        .cloned()
                    {
                        crate::history_detail::present(&b.window(), &b.rt, &op);
                    }
                }
                return glib::Propagation::Stop;
            }
            let mods = Mods::of(state);
            if mods.plain() && matches!(key, gtk4::gdk::Key::Tab | gtk4::gdk::Key::ISO_Left_Tab) {
                // The history list shares the panel with the queue, so it is the
                // same stop on the cycle.
                step(&b, Stop::Queue, !mods.shift);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    ));
    browser.history_list.add_controller(keys);

    scroller.set_child(Some(&browser.queue_list));
    panel.append(&scroller);
    panel
}

/// How tall the panel's scroller is allowed to be, in one place so the test
/// below builds the shape that ships rather than a description of it.
///
/// A minimum as well as a maximum. The maximum stops a long queue eating the
/// listings; without the minimum the panes' own minimum squeezes the queue
/// down to one clipped row, which hides the failure underneath the transfer
/// you were watching.
///
/// 80 rather than 130, and the drag handle makes that safe. The old number
/// existed so the panes could not squeeze the queue "down to one clipped row"
/// — still true, and still the reason this is not zero. What changed is who
/// decides: the divider is draggable and its position is remembered, so a
/// person who wants six job rows takes them and keeps them, and the floor only
/// has to be low enough that a 540 px window can exist.
///
/// **And it takes whatever the divider gives it.** Those two numbers are a
/// *request*, not an allocation: `max_content_height` caps the height the
/// scroller asks for, and a `GtkBox` hands its spare height to a child that
/// expands and to no one else. Without `vexpand` the panel went on asking for
/// head + 80 inside an end pane the divider had just made 300 tall, and the
/// difference was painted as an empty strip below the last job row — so
/// dragging the queue bigger made the blank area bigger and the list no
/// taller, which is the opposite of what the handle promises.
fn shape_panel_scroller(scroller: &ScrolledWindow) {
    scroller.set_policy(PolicyType::Never, PolicyType::Automatic);
    scroller.set_propagate_natural_height(true);
    scroller.set_min_content_height(80);
    scroller.set_max_content_height(210);
    scroller.set_vexpand(true);
}

/// The operation a history row refers to, when it can be undone.
fn history_at(browser: &Rc<Browser>, index: i32) -> Option<u64> {
    let index = usize::try_from(index).ok()?;
    browser.history_ids.borrow().get(index).copied().flatten()
}

/// The job a queue row refers to, and what state it is in.
fn job_at(browser: &Rc<Browser>, index: i32) -> Option<(u64, queue_view::State)> {
    let index = usize::try_from(index).ok()?;
    let id = *browser.queue_ids.borrow().get(index)?;
    let state = browser.queue_states.borrow().get(index)?.clone();
    Some((id, state))
}

/// Ask the daemon to do something to a job.
fn act(browser: &Rc<Browser>, id: u64, action: queue_view::JobAction) {
    if let Some(client) = browser.queue.borrow().as_ref() {
        queue_reply(browser, client.act(id, action));
    }
}

fn queue_reply(browser: &Rc<Browser>, reply: crate::queue::Command) {
    let weak = Rc::downgrade(browser);
    glib::spawn_future_local(async move {
        let reason = match reply.await {
            Ok(Ok(())) => return,
            Ok(Err(reason)) => reason,
            Err(_) => "The daemon did not answer. Check Transfers before trying again.".into(),
        };
        if let Some(browser) = weak.upgrade() {
            browser.error.set_text(&reason);
            browser.error.set_visible(true);
        }
    });
}

/// Reach the daemon, then keep the panel in step with it.
fn attach_daemon(browser: &Rc<Browser>) {
    let rx = QueueClient::connect(browser.rt.clone());
    let weak = Rc::downgrade(browser);
    let subscription = glib::spawn_future_local(async move {
        let Some(browser) = weak.upgrade() else {
            return;
        };
        let (client, mut updates) = match rx.await {
            Ok(Ok(pair)) => pair,
            Ok(Err(reason)) => {
                // Not fatal. Browsing never needed the daemon; only transfers
                // do, and the panel is where that should be said.
                tracing::warn!(%reason, "no transfer daemon");
                browser
                    .queue_summary
                    .set_text(&format!("{reason} You can still browse."));
                return;
            }
            Err(_) => {
                browser
                    .queue_summary
                    .set_text("The transfer daemon check did not finish.");
                return;
            }
        };
        *browser.queue.borrow_mut() = Some(client);
        // The same daemon, a different interface. Connected here so the history
        // toggle is live from the moment the queue is.
        if let Ok(Some(history)) = crate::history::HistoryClient::connect(browser.rt.clone()).await
        {
            *browser.history.borrow_mut() = Some(history);
        }
        // And the third. Delete, rename and new folder go through the daemon
        // for the same reason transfers do: it owns the journal and the kept
        // copies, so anything done here would be something the history could
        // not show and the user could not put back.
        if let Ok(Ok(files)) = crate::files::FilesClient::connect(browser.rt.clone()).await {
            *browser.files.borrow_mut() = Some(files);
        }
        // And the fourth, for files open in an editor. Its own updates loop,
        // because its signal is its own: a window watching what it is editing
        // must not have to filter a signal that fires on every byte-count
        // checkpoint of every transfer.
        attach_edits(&browser);

        drop(browser);
        loop {
            let Some(browser) = weak.upgrade() else {
                return;
            };
            let snapshot = updates.borrow_and_update().clone();
            match snapshot {
                Ok(jobs) => render_queue(&browser, &jobs),
                Err(reason) => browser.queue_summary.set_text(&reason),
            }
            drop(browser);
            if updates.changed().await.is_err() {
                break;
            }
        }
        if let Some(browser) = weak.upgrade() {
            browser.queue.borrow_mut().take();
            browser
                .queue_summary
                .set_text("Lost contact with the transfer daemon. Reopen Owlery to reconnect.");
        }
    });
    browser.subscriptions.borrow_mut().push(subscription);
}

/// Watch the daemon's edit sessions until this screen closes.
fn attach_edits(browser: &Rc<Browser>) {
    let rx = crate::edit::EditClient::connect(browser.rt.clone());
    let weak = Rc::downgrade(browser);
    let subscription = glib::spawn_future_local(async move {
        let Ok(Ok((client, mut updates))) = rx.await else {
            // Silent, unlike the queue's. The queue reports because a window
            // with no daemon cannot transfer and the user needs telling before
            // they try; here `edit_selection` says it at the moment somebody
            // asks, which is when it is worth a sentence.
            tracing::warn!("no edit interface on the daemon");
            return;
        };
        if let Some(browser) = weak.upgrade() {
            *browser.edits.borrow_mut() = Some(client);
        }
        loop {
            let Some(browser) = weak.upgrade() else {
                return;
            };
            let snapshot = updates.borrow_and_update().clone();
            match snapshot {
                Ok(open) => render_edits(&browser, &open),
                Err(reason) => {
                    browser.error.set_text(&reason);
                    browser.error.set_visible(true);
                }
            }
            drop(browser);
            if updates.changed().await.is_err() {
                break;
            }
        }
    });
    browser.subscriptions.borrow_mut().push(subscription);
}

/// Re-read the journal and redraw the history list.
///
/// `focus` puts the cursor on the newest entry, which is what opening the panel
/// should do — you pressed Ctrl+H to look at what just happened, so the thing
/// that just happened is where the keyboard belongs. Background refreshes pass
/// `false`, or a finishing transfer would yank focus out of whatever the user
/// was doing.
fn refresh_history(browser: &Rc<Browser>, focus: bool) {
    let Some(client) = browser.history.borrow().clone() else {
        if focus {
            browser
                .error
                .set_text("History is unavailable. Check the transfer daemon and reopen History.");
            browser.error.set_visible(true);
        }
        return;
    };
    if focus {
        browser.history_focus.set(true);
    }
    if browser.history_reading.replace(true) {
        browser.history_again.set(true);
        return;
    }
    let rx = client.recent();
    let weak = Rc::downgrade(browser);
    glib::spawn_future_local(async move {
        let result = rx.await;
        let Some(browser) = weak.upgrade() else {
            return;
        };
        browser.history_reading.set(false);
        let again = browser.history_again.replace(false);
        let focus = browser.history_focus.replace(false);
        if !browser.showing_history.get() {
            return;
        }
        match result.unwrap_or_else(|_| {
            Err("The daemon did not answer. Close and reopen History to retry.".into())
        }) {
            Ok(ops) => render_history(&browser, ops, focus),
            Err(reason) => {
                browser.error.set_text(&reason);
                browser.error.set_visible(true);
            }
        }
        if again {
            refresh_history(&browser, false);
        }
    });
}

fn render_history(
    browser: &Rc<Browser>,
    ops: Vec<owlery_daemon::service::OperationView>,
    focus: bool,
) {
    // Only the toggle that requested the list may yield to the newest
    // row. A later choice belongs to the user, especially since Enter
    // undoes the selected operation.
    let focus = focus && browser.history_toggle.is_focus();
    let list = &browser.history_list;
    let had_focus = list.focus_child().is_some();
    let selected = list.selected_row().and_then(|row| {
        browser
            .history_operations
            .borrow()
            .get(row.index() as usize)
            .map(|op| op.id)
    });
    let changed = list.first_child().is_none() || *browser.history_operations.borrow() != ops;
    if !changed && !focus {
        return;
    }
    let index = if focus {
        Some(0)
    } else {
        selected.and_then(|id| ops.iter().position(|op| op.id == id))
    };
    if changed {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        let mut ids = Vec::with_capacity(ops.len());
        if ops.is_empty() {
            let note = text(&history_view::empty_note(), &["job-detail"]);
            note.set_wrap(true);
            let row = ListBoxRow::new();
            row.set_activatable(false);
            let holder = shell(&["job-row"]);
            holder.append(&note);
            row.set_child(Some(&holder));
            list.append(&row);
        }
        for op in &ops {
            let row = history_view::Row::of(op, now);
            ids.push(row.undoable.then_some(row.id));
            let container = ListBoxRow::new();
            container.set_child(Some(&history_widget(browser, &row, op)));
            list.append(&container);
        }
        *browser.history_ids.borrow_mut() = ids;
        *browser.history_operations.borrow_mut() = ops;
    }
    if let Some(row) = index.and_then(|i| list.row_at_index(i as i32)) {
        list.select_row(Some(&row));
        if focus || had_focus {
            row.grab_focus();
        }
    } else if had_focus {
        // No longer listed. Never redirect Enter to an unrelated Undo.
        browser.history_toggle.grab_focus();
    }
}

fn history_widget(
    browser: &Rc<Browser>,
    row: &history_view::Row,
    op: &owlery_daemon::service::OperationView,
) -> GBox {
    let line = shell(&[
        "job-row",
        if row.failed { "job-failed" } else { "job-done" },
    ]);
    line.set_spacing(3);

    let top = shell(&[]);
    top.set_orientation(Orientation::Horizontal);
    top.set_spacing(6);
    let name = text(&row.title, &["job-name"]);
    name.set_hexpand(true);
    name.set_wrap(false);
    name.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    top.append(&name);

    let versions = Button::with_label("Versions / diff");
    versions.set_tooltip_text(Some("Show versions and compare this file"));
    versions.add_css_class("small");
    let operation = op.clone();
    versions.connect_clicked(glib::clone!(
        #[weak(rename_to = b)]
        browser,
        move |_| crate::history_detail::present(&b.window(), &b.rt, &operation)
    ));
    top.append(&versions);

    if row.undoable {
        // Only where there is something to put back. A button that explains
        // itself only after being pressed is a button that gets pressed by
        // people finding out what it does.
        let undo = Button::with_label("Undo");
        undo.add_css_class("small");
        undo.set_valign(Align::Center);
        undo.set_tooltip_text(Some("Restore the kept version (Enter)"));
        let id = row.id;
        undo.connect_clicked(glib::clone!(
            #[weak]
            browser,
            move |_| undo_operation(&browser, id)
        ));
        top.append(&undo);
    }
    line.append(&top);

    let detail = text(&row.detail, &["job-detail"]);
    detail.set_wrap(true);
    detail.set_lines(2);
    detail.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    detail.set_tooltip_text(Some(&row.detail));
    line.append(&detail);
    line
}

fn undo_operation(browser: &Rc<Browser>, id: u64) {
    let Some(client) = browser.history.borrow().clone() else {
        return;
    };
    browser.status.set_text("Putting it back…");
    let rx = client.undo(id);
    let browser = Rc::clone(browser);
    glib::spawn_future_local(async move {
        match rx.await {
            Ok(Ok(said)) => {
                browser.status.set_text(&said);
                // The undo is itself an operation, so the list it came from is
                // now out of date.
                refresh_history(&browser, false);
                // ...and so is whichever pane is showing the restored file.
                refresh(&browser.local);
                refresh(&browser.remote);
            }
            Ok(Err(reason)) => {
                browser.error.set_text(&reason);
                browser.error.set_visible(true);
            }
            Err(_) => {
                browser.error.set_text("the daemon did not answer");
                browser.error.set_visible(true);
            }
        }
    });
}

/// Put the divider where it was left, and remember where it is moved to.
///
/// Applied after the first allocation rather than now: a `GtkPaned` that has
/// never been given a size reports a height of zero, and a position computed
/// from that puts the queue at the top of a window it has not measured yet.
fn restore_queue_height(split: &gtk4::Paned) {
    // How long after a layout change a position is still that change's doing
    // rather than a person's. Nothing can be dragged in the first quarter
    // second of a window, and a drag lasts longer than one.
    const SETTLING: std::time::Duration = std::time::Duration::from_millis(500);

    let quiet_until = Rc::new(Cell::new(std::time::Instant::now() + SETTLING));
    let wanted = owlery_settings::Settings::current().queue_height;
    if wanted > 0 {
        let split_weak = split.downgrade();
        let quiet = Rc::clone(&quiet_until);
        // **Waited for, not scheduled once.** A `GtkPaned` that has never been
        // given a size reports a height of zero, and a position computed from
        // that puts the queue at the top of a window nobody has measured yet —
        // so this has to happen after the first allocation. An idle callback is
        // *usually* after it and is not always: the same run of
        // `scripts/uitest/divider.sh` restored the height one time and opened at
        // the floor the next, off nothing but scheduling, and an `if height > 0`
        // that quietly does nothing is exactly the shape that hides it. So it
        // waits for a frame with a real height, for a second at most.
        let mut tries = 0;
        glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
            let Some(split) = split_weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            tries += 1;
            let height = split.height();
            if height <= 0 {
                return if tries < 60 {
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                };
            }
            // Clamped by GTK itself against both children's minimums, so a
            // stored height from a taller screen cannot push the listings off
            // this one. **Not below zero, though, which GTK reads as a
            // different instruction entirely**: the position property's floor
            // is -1 and -1 means *unset*, so a height saved on a big screen and
            // reopened on a small one came out negative, was read as "no
            // position at all", and put the queue back at its natural floor —
            // the smallest it can be, in answer to a request for the largest.
            // Zero is the honest version of the same request, and GTK raises it
            // to whatever the panes above can spare.
            quiet.set(std::time::Instant::now() + SETTLING);
            let wanted = i32::try_from(wanted).unwrap_or(i32::MAX);
            split.set_position(height.saturating_sub(wanted).max(0));
            glib::ControlFlow::Break
        });
    }

    // Written once the drag stops rather than on every pixel of it: the position
    // notifies continuously, and a settings file rewritten sixty times a second
    // is a settings file that will eventually be torn in half by a crash.
    //
    // **Not on the button release, which is where this started and why nothing
    // was ever written.** `GtkPaned` claims the pointer sequence the moment a
    // press lands on its handle, and a claim cancels every other gesture in the
    // chain — so the `GestureClick` hung on this widget to catch the end of the
    // drag was cancelled by the very drag it existed to record, and
    // `connect_released` never ran once. A queue dragged taller came back at its
    // old height on the next launch, silently, and the settings file it was
    // supposed to be in did not exist. `scripts/uitest/divider.sh` is what found
    // it: it drags the handle and then looks for the file.
    //
    // The position moves for two reasons and only one of them is a decision.
    // **A layout that clamps the queue must not be recorded as a choice to make
    // it smaller**: the same person opening the same window on a shorter screen
    // would come back to a queue they never shrank, and the height they *did*
    // choose would be gone. So two things are skipped — a notification that
    // arrives while the split's own height is changing, which is a window being
    // resized rather than a handle being moved, and anything within `SETTLING`
    // of the restore above, which is GTK reporting back the number it was just
    // handed, possibly clamped.
    let pending: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let last_split = Cell::new(0);
    split.connect_position_notify(move |split| {
        let full = split.height();
        if last_split.replace(full) != full {
            return;
        }
        if std::time::Instant::now() < quiet_until.get() {
            return;
        }
        let height = full - split.position();
        if height <= 0 {
            return;
        }
        if let Some(id) = pending.borrow_mut().take() {
            id.remove();
        }
        let mine = Rc::clone(&pending);
        let id = glib::timeout_add_local_once(std::time::Duration::from_millis(250), move || {
            mine.borrow_mut().take();
            remember_queue_height(u32::try_from(height).unwrap_or(0));
        });
        *pending.borrow_mut() = Some(id);
    });
}

/// Write the divider's resting place to the settings file.
///
/// Failure is logged and swallowed, as everywhere else that writes a layout
/// preference: the split still applies to this window and only the remembering
/// is lost.
fn remember_queue_height(height: u32) {
    let Some(path) = owlery_settings::Settings::path() else {
        return;
    };
    let (mut settings, problem) = owlery_settings::Settings::load(&path);
    if problem.is_some() || settings.read_only() {
        return;
    }
    if settings.queue_height == height {
        return;
    }
    settings.queue_height = height;
    if let Err(e) = settings.save(&path) {
        tracing::warn!(error = %e, "could not save the queue height");
    }
}

/// Draw the panel again from the last thing the daemon said.
fn redraw_queue(browser: &Rc<Browser>) {
    let jobs = browser.queue_jobs.borrow().clone();
    render_queue(browser, &jobs);
}

fn render_queue(browser: &Rc<Browser>, jobs: &[JobView]) {
    refresh_destinations(browser, jobs);
    let panel = Panel::of(jobs);
    let settings = owlery_settings::Settings::current();
    let scheduled = settings.bandwidth_now("").paused;
    if scheduled
        && jobs
            .iter()
            .any(|j| matches!(j.state.as_str(), "queued" | "running"))
    {
        browser.queue_summary.set_text(&format!(
            "{} · Waiting for the bandwidth window",
            panel.summary
        ));
    } else {
        browser.queue_summary.set_text(&panel.summary);
    }
    // Hidden rather than blanked when nothing is moving: an empty label still
    // holds its width, and the summary next to it would sit off-centre for the
    // whole time the queue is idle.
    match &panel.throughput {
        Some(rate) => {
            browser.queue_throughput.set_text(rate);
            browser.queue_throughput.set_visible(true);
        }
        None => browser.queue_throughput.set_visible(false),
    }
    // Hidden while the history is showing: they act on the queue, and the queue
    // is not what is on screen.
    browser.queue_clearable.set(panel.has_clearable);
    browser.queue_has_pending.set(panel.has_pending);
    let queue_showing = !browser.showing_history.get();
    browser
        .clear_button
        .set_visible(queue_showing && panel.has_clearable);
    browser
        .cancel_all_button
        .set_visible(queue_showing && panel.has_pending);

    // A finished job is a new line of history.
    if browser.showing_history.get() {
        refresh_history(browser, false);
    }

    report_finished_run(browser, jobs);
    *browser.queue_jobs.borrow_mut() = jobs.to_vec();

    // Disarm the confirmation only when the *count it quoted* changes — not on
    // every queue update.
    //
    // The queue updates at the engine's progress cadence, four times a second
    // during a transfer, and disarming on each one made "Cancel all" impossible
    // to confirm at the only moment it matters: the first press armed it, a
    // progress tick wiped it 250 ms later, and the second press only armed it
    // again. The rule was always "the count it quoted is no longer the count on
    // screen"; this is that rule, rather than "anything happened".
    let pending = panel
        .rows
        .iter()
        .filter(|r| r.state.is_cancellable())
        .count();
    if browser.queue_pending.replace(pending) != pending && browser.cancel_armed.replace(false) {
        browser.cancel_all_button.set_label("Cancel all");
        draw_hints(browser);
    }

    let selected = browser
        .queue_list
        .selected_row()
        .and_then(|r| job_at(browser, r.index()).map(|(id, _)| id));

    // **The rows are rewritten, not rebuilt, while their shape is unchanged.**
    //
    // This panel redraws four times a second during a transfer, and it used to
    // destroy every row widget and build new ones each time. That made the
    // buttons on a row unclickable: GTK emits `clicked` only when the press and
    // the release land on the same widget, and the button under the pointer was
    // being replaced every 250 ms, so a press would arrive at one instance and
    // the release at its successor. The X on a running transfer did nothing at
    // all, which is the one moment somebody wants it — and every other row went
    // with it, because one running job redraws the whole list.
    //
    // Reported from use. Nothing could have caught it from the outside: the
    // handler is correct, the daemon's `Cancel` is correct, and each is tested.
    // Only the rate at which the widget holding the handler was discarded was
    // wrong, and no test presses a button.
    let playful = settings.playful_progress;
    let shape: Vec<JobShape> = panel
        .rows
        .iter()
        .map(|r| JobShape {
            id: r.id,
            state: r.state.clone(),
            has_bar: r.progress.is_some(),
            owlish: playful,
        })
        .collect();

    let rebuild = *browser.queue_shape.borrow() != shape;
    let restore_focus = rebuild && browser.queue_list.focus_child().is_some();
    if !rebuild {
        // Same jobs, same states, same bars: only the words and the fractions
        // have moved. Writing into the existing widgets leaves every button
        // where the pointer found it.
        for (cells, row) in browser.queue_cells.borrow().iter().zip(&panel.rows) {
            cells.name.set_text(&row.title);
            cells.detail.set_text(&row.detail);
            cells.detail.set_tooltip_text(Some(&row.detail));
            if let (Some(bar), Some(fraction)) = (&cells.bar, row.progress) {
                bar.set_fraction(fraction);
            }
            if let (Some(owl), Some(fraction)) = (&cells.owl, row.progress) {
                owl.advance(fraction, row.state == queue_view::State::Running);
            }
        }
    } else {
        while let Some(child) = browser.queue_list.first_child() {
            browser.queue_list.remove(&child);
        }
        let mut cells = Vec::with_capacity(panel.rows.len());
        for row in &panel.rows {
            let container = ListBoxRow::new();
            let (widget, row_cells) = job_widget(browser, row, playful);
            container.set_child(Some(&widget));
            browser.queue_list.append(&container);
            cells.push(row_cells);
        }
        *browser.queue_cells.borrow_mut() = cells;
        *browser.queue_shape.borrow_mut() = shape;
    }
    *browser.queue_ids.borrow_mut() = panel.rows.iter().map(|r| r.id).collect();
    *browser.queue_states.borrow_mut() = panel.rows.iter().map(|r| r.state.clone()).collect();

    // The queue redraws on every progress tick — four times a second during a
    // transfer — so keeping the selection on the same *job* is what stops the
    // cursor sliding off whatever the user was about to press Delete on.
    if let Some(row) = selected
        .and_then(|id| panel.rows.iter().position(|r| r.id == id))
        .and_then(|i| browser.queue_list.row_at_index(i as i32))
    {
        browser.queue_list.select_row(Some(&row));
        if restore_focus {
            row.grab_focus();
        }
    } else if restore_focus {
        browser.history_toggle.grab_focus();
    }
}

/// Say what the run came to, once, at the moment it stops.
///
/// The window is the right place for this even though the daemon owns the work:
/// it is a thing to *tell someone*, and when nobody is watching there is nobody
/// to tell — the failures stay in the queue with their reasons and in the
/// journal either way. What is not the window's is deciding what counts as
/// finished, which is `queue_view::finished_run`, tested with no display.
///
/// The status line rather than a dialog. A modal after a two-hundred-file upload
/// is a modal people learn to dismiss before reading, and the failed rows are
/// already on screen underneath it with their reasons and a Retry each; what was
/// missing was being told at all.
fn report_finished_run(browser: &Rc<Browser>, jobs: &[JobView]) {
    let Some(run) = queue_view::finished_run(jobs) else {
        // Still going, or nothing ran. Either way the next quiet moment is a new
        // run and deserves its own report — and the last one's verdict is taken
        // down now rather than left sitting beside a transfer in progress,
        // where it reads as being about the work on screen.
        if !browser.run_reported.replace(false) {
            return;
        }
        browser.run_report.set_visible(false);
        return;
    };
    if browser.run_reported.replace(true) {
        // Coalescing can skip the "running" snapshot of a short job.
        // Keep the opening snapshot quiet, but report a new completion.
        let previous = browser.queue_jobs.borrow();
        let prior: HashSet<_> = previous.iter().map(|j| (j.id, &j.state)).collect();
        if prior.is_empty() || jobs.iter().all(|j| prior.contains(&(j.id, &j.state))) {
            if jobs.len() < prior.len() {
                browser.run_report.set_visible(false);
            }
            return;
        }
    }
    browser.run_report.set_text(&run.sentence());
    browser.run_report.set_visible(true);
    // Danger styling only when something was actually lost — "fail soft and
    // loud", and a line that shouted every time a copy succeeded would teach
    // people not to read it. `.error` is the class the footer's own problem
    // label wears, so there is one definition of what a bad line looks like.
    if run.is_clean() {
        browser.run_report.remove_css_class("error");
    } else {
        browser.run_report.add_css_class("error");
    }
}

fn refresh_destinations(browser: &Rc<Browser>, jobs: &[JobView]) {
    let changes = queue_view::changes(
        jobs,
        &mut browser.settled.borrow_mut(),
        &browser.host,
        &browser.local.here(),
        &browser.remote.here(),
    );
    if changes.local {
        refresh(&browser.local);
    }
    if changes.remote {
        refresh(&browser.remote);
    }
}

/// An owl carrying the file across the row, instead of a bar.
///
/// The product is called Owlery because an owlery is where messenger owls are
/// kept. A file crossing a gap between two machines is the thing the name is
/// about, so the one place this window can afford a flourish is the widget that
/// draws that crossing.
///
/// **It never invents motion.** The wings beat at the rate the job is actually
/// progressing, worked out from how much the fraction moved since the last
/// frame — so a stalled transfer glides, a fast one flaps hard, and you can see
/// which from across the room without reading the number. That is the whole
/// argument for it over a bar: the queue is always visible
/// precisely so a slow transfer is distinguishable from
/// a dead one, and this is a second channel saying the same thing. A paused or
/// queued job is drawn still, because a moving thing is a claim that something
/// is happening. A job whose total is unknown gets no owl and no bar at all —
/// that decision is `queue_view::progress_of`'s and is not this widget's to
/// reverse.
///
/// Colour comes from CSS (`.job-owl { color: … }`), never from constants here.
/// Two reasons: the no-literal-hex rule, and that the theme can change under a
/// running window — a colour read once at construction would be the old palette
/// until the next transfer.
struct Owl {
    area: gtk4::DrawingArea,
    /// Where the owl is, `0.0..=1.0`. Kept apart from the widget so a redraw
    /// can be asked for without the fraction being a property lookup.
    fraction: Rc<Cell<f64>>,
    /// Wing phase in radians, advanced by the frame clock rather than by the
    /// progress tick — the panel updates four times a second, which is a
    /// stutter, not a wingbeat.
    phase: Rc<Cell<f64>>,
    /// How hard to beat, `0.0..=1.0`, smoothed from the progress rate.
    effort: Rc<Cell<f64>>,
    /// The tick callback, dropped when the owl stops needing one.
    ticker: Rc<RefCell<Option<gtk4::TickCallbackId>>>,
}

impl Owl {
    /// How tall the owl's strip is. Bigger than the 4 px bar it replaces, which
    /// is the cost of this whole idea: the queue panel is capped at 210 px and
    /// `dense` exists for people who would rather see more rows.
    ///
    /// 18 rather than 16 because the ear tufts are what make a round blob read
    /// as an owl, and at 16 their apex landed just above the widget's top edge
    /// and was clipped flat — which is exactly the detail the whole thing rests
    /// on. See `draw_owl` for the proportions that have to fit inside this.
    const HEIGHT: i32 = 18;

    fn new(outbound: bool, fraction: f64, moving: bool) -> Owl {
        let area = gtk4::DrawingArea::new();
        area.add_css_class("job-owl");
        area.set_content_height(Self::HEIGHT);
        area.set_hexpand(true);

        let owl = Owl {
            area,
            fraction: Rc::new(Cell::new(fraction.clamp(0.0, 1.0))),
            phase: Rc::new(Cell::new(0.0)),
            effort: Rc::new(Cell::new(0.0)),
            ticker: Rc::new(RefCell::new(None)),
        };

        let (f, p, e) = (
            Rc::clone(&owl.fraction),
            Rc::clone(&owl.phase),
            Rc::clone(&owl.effort),
        );
        owl.area.set_draw_func(move |area, cr, width, height| {
            draw_owl(area, cr, width, height, f.get(), p.get(), e.get(), outbound);
        });
        owl.set_moving(moving);
        owl
    }

    /// Move the owl, and work out how hard it is working.
    fn advance(&self, fraction: f64, moving: bool) {
        let fraction = fraction.clamp(0.0, 1.0);
        let gained = (fraction - self.fraction.get()).max(0.0);
        self.fraction.set(fraction);
        // Rate of *progress*, not bytes per second, and that is the right
        // choice rather than a convenient one: what somebody glancing at this
        // wants to know is whether the thing is moving, and a small file
        // finishing quickly is moving. Smoothed towards the new reading so a
        // single slow tick does not drop the wings.
        let reading = (gained * 8.0).clamp(0.0, 1.0);
        let smoothed = self.effort.get() * 0.6 + reading * 0.4;
        self.effort.set(smoothed);
        self.set_moving(moving);
        self.area.queue_draw();
    }

    /// Start or stop the frame clock.
    ///
    /// A tick callback is only held while there is something to animate, so an
    /// idle queue of forty finished rows costs nothing per frame.
    fn set_moving(&self, moving: bool) {
        let wanted =
            moving && gtk4::Settings::default().is_some_and(|s| s.is_gtk_enable_animations());
        let mut ticker = self.ticker.borrow_mut();
        match (wanted, ticker.take()) {
            (true, Some(id)) => *ticker = Some(id),
            (true, None) => {
                let (p, e) = (Rc::clone(&self.phase), Rc::clone(&self.effort));
                let id = self.area.add_tick_callback(move |area, clock| {
                    // Frame time is microseconds; the beat is slow at rest and
                    // quick under load, and never stops entirely while running —
                    // a bird that has stopped moving its wings is falling.
                    let seconds = clock.frame_time() as f64 / 1_000_000.0;
                    let beats = 2.0 + e.get() * 8.0;
                    p.set(seconds * beats * std::f64::consts::TAU);
                    area.queue_draw();
                    glib::ControlFlow::Continue
                });
                *ticker = Some(id);
            }
            (false, Some(id)) => id.remove(),
            (false, None) => {}
        }
    }
}

/// Paint one owl over its trail.
#[allow(clippy::too_many_arguments)]
fn draw_owl(
    area: &gtk4::DrawingArea,
    cr: &gtk4::cairo::Context,
    width: i32,
    height: i32,
    fraction: f64,
    phase: f64,
    effort: f64,
    outbound: bool,
) {
    let (w, h) = (f64::from(width), f64::from(height));
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let ink = area.color();
    let (r, g, b) = (
        f64::from(ink.red()),
        f64::from(ink.green()),
        f64::from(ink.blue()),
    );

    // The owl needs room to sit inside the strip without clipping its tufts.
    // Everything below is a multiple of `body`, and the tallest thing drawn is
    // a tuft at `body * 1.5` above the middle — so `body` may not exceed
    // `h / 2 / 1.5`, or the bird loses its ears to the top edge.
    let body = (h * 0.28).min(h / 3.2);
    let margin = body * 1.6;
    let span = (w - margin * 2.0).max(1.0);
    // Downloads fly the other way. The panes already care which direction bytes
    // are going; so does the bird.
    let travelled = if outbound { fraction } else { 1.0 - fraction };
    let x = margin + span * travelled;
    let mid = h / 2.0;

    // The trail: where it has already been. Drawn at a fraction of the ink so
    // the owl itself stays the thing the eye lands on. Alpha, not a second
    // colour, so this needs no new palette token.
    cr.set_source_rgba(r, g, b, 0.30);
    cr.set_line_width((h * 0.14).max(1.5));
    cr.set_line_cap(gtk4::cairo::LineCap::Round);
    let (from, to) = if outbound {
        (margin, x)
    } else {
        (x, w - margin)
    };
    if to > from {
        cr.move_to(from, mid);
        cr.line_to(to, mid);
        let _ = cr.stroke();
    }

    cr.set_source_rgba(r, g, b, 1.0);

    // Wings, drawn first so the body sits over their roots. They beat around
    // the horizontal; `effort` is how far they swing, so a stalled transfer is
    // a glide rather than a stall in mid-air.
    let swing = (0.25 + effort * 0.75) * phase.sin();
    let wing = body * 1.45;
    for side in [-1.0_f64, 1.0] {
        cr.save().ok();
        cr.translate(x, mid);
        // Rooted just below the middle so the wing reads as attached to a body
        // rather than as a second head; the tip is what moves.
        cr.move_to(0.0, body * 0.15);
        cr.line_to(side * wing, -swing * body * 1.1 - body * 0.15);
        cr.line_to(side * wing * 0.5, body * 0.55);
        cr.close_path();
        let _ = cr.fill();
        cr.restore().ok();
    }

    // Ear tufts, which are what make a round shape read as an owl at this size.
    for side in [-1.0_f64, 1.0] {
        cr.move_to(x + side * body * 0.72, mid - body * 0.52);
        cr.line_to(x + side * body * 1.02, mid - body * 1.5);
        cr.line_to(x + side * body * 0.08, mid - body * 0.92);
        cr.close_path();
    }
    let _ = cr.fill();

    // The body.
    cr.arc(x, mid, body, 0.0, std::f64::consts::TAU);
    let _ = cr.fill();
}

/// What about a queue row decides which widgets it needs, as opposed to what
/// those widgets say.
///
/// The state decides the buttons (`queue_view::actions_for`) and whether there
/// is a progress fraction decides whether there is a bar. Everything else about
/// a row — its title, its detail line, how far along it is — is text that can be
/// written into widgets that already exist.
#[derive(Debug, Clone, PartialEq, Eq)]
struct JobShape {
    id: u64,
    state: queue_view::State,
    has_bar: bool,
    /// Which progress widget the row is wearing. In the shape rather than read
    /// per tick so that turning the setting off swaps the widget once, instead
    /// of every row quietly disagreeing with the next redraw.
    owlish: bool,
}

/// The parts of a drawn queue row that a progress tick rewrites.
struct JobCells {
    name: Label,
    detail: Label,
    bar: Option<ProgressBar>,
    owl: Option<Owl>,
}

fn job_widget(browser: &Rc<Browser>, row: &JobRow, playful: bool) -> (GBox, JobCells) {
    let line = shell(&["job-row", row.state.css_class()]);
    line.set_spacing(3);

    let top = shell(&[]);
    top.set_orientation(Orientation::Horizontal);
    top.set_spacing(6);
    let name = text(&row.title, &["job-name"]);
    name.set_hexpand(true);
    name.set_wrap(false);
    name.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    top.append(&name);

    // Which buttons a row gets is decided in `queue_view` and tested there, so
    // there is no state whose controls are decided by whoever last edited this
    // function.
    for action in queue_view::actions_for(&row.state) {
        let button = Button::from_icon_name(action.icon());
        button.add_css_class("job-action");
        button.set_valign(Align::Center);
        crate::window::describe_icon(&button, action.tooltip());
        let id = row.id;
        button.connect_clicked(glib::clone!(
            #[weak]
            browser,
            move |_| {
                act(&browser, id, action);
            }
        ));
        top.append(&button);
    }
    line.append(&top);

    let detail = text(&row.detail, &["job-detail"]);
    detail.set_wrap(true);
    // Two lines, then ellipsis, with the whole thing on hover. A failure reason
    // can be a paragraph of nested causes, and a row that grows to fit one
    // pushes the rest of the queue out of sight — but truncating with no way
    // back to the full text would hide the only thing that explains it.
    detail.set_lines(2);
    detail.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    detail.set_tooltip_text(Some(&row.detail));
    line.append(&detail);

    // No bar when the fraction is unknown. An empty or pulsing bar would imply a
    // measurement we do not have; the detail line already says "so far".
    // One or the other, never both, and only when there is a fraction to draw.
    // `progress_of` returning `None` is the window refusing to imply a
    // measurement it does not have, and neither widget may reverse that.
    let mut bar = None;
    let mut owl = None;
    if let Some(fraction) = row.progress {
        if playful {
            let bird = Owl::new(
                row.outbound,
                fraction,
                row.state == queue_view::State::Running,
            );
            line.append(&bird.area);
            owl = Some(bird);
        } else {
            let widget = ProgressBar::new();
            widget.set_fraction(fraction);
            widget.add_css_class("job-bar");
            line.append(&widget);
            bar = Some(widget);
        }
    }

    let cells = JobCells {
        name: name.clone(),
        detail: detail.clone(),
        bar,
        owl,
    };
    (line, cells)
}

#[cfg(test)]
mod destination_tests {
    use super::*;

    #[tokio::test]
    async fn a_batch_reports_the_confirmed_count_and_never_submits_the_rest() {
        let asked = Cell::new(0);
        let requests = (0..3).map(|i| {
            asked.set(asked.get() + 1);
            let (tx, rx) = oneshot::channel();
            let result = if i == 1 {
                Err("no space".into())
            } else {
                Ok(i)
            };
            tx.send(result).unwrap();
            rx
        });
        assert_eq!(submit(requests).await, Err((1, "no space".into())));
        assert_eq!(asked.get(), 2);
        let (tx, rx) = oneshot::channel();
        drop(tx);
        assert_eq!(submit(std::iter::once(rx)).await.unwrap_err().0, 0);
    }

    #[tokio::test]
    async fn keep_both_checks_sibling_names_not_just_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("mail.txt");
        let sibling = dir.path().join("mail (2).txt");
        std::fs::write(&original, "earlier").unwrap();
        std::fs::write(&sibling, "another").unwrap();
        let dest = LocalFs::new(Handle::current());
        let root = dir.path().to_str().unwrap();
        let plan = transfer_plan::plan("/input", root, &[Found::file("mail.txt")]);
        let check = transfer_plan::DestinationCheck::new(root, &plan);
        let taken = dest.existing(check).await.unwrap().unwrap();
        assert!(taken.contains_key(sibling.to_str().unwrap()));
    }

    #[tokio::test]
    async fn unavailable_destinations_and_directory_links_cannot_be_treated_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let plan = transfer_plan::plan("/input", root, &[Found::file("folder/mail.txt")]);
        let check = || transfer_plan::DestinationCheck::new(root, &plan);
        let dest = LocalFs::new(Handle::current());
        assert!(dest.existing(check()).await.unwrap().unwrap().is_empty());
        std::os::unix::fs::symlink(dir.path(), dir.path().join("folder")).unwrap();
        assert!(dest.existing(check()).await.unwrap().is_err());
        let session = Session {
            rt: Handle::current(),
            transport: Arc::new(Mutex::new(None)),
        };
        assert!(session.existing(check()).await.unwrap().is_err());
        let gone = check();
        dir.close().unwrap();
        assert!(dest.existing(gone).await.unwrap().is_err());
    }
}

#[cfg(test)]
mod queue_shape_tests {
    use super::*;
    use crate::queue_view::{JobRow, State};

    fn shape_of(row: &JobRow) -> JobShape {
        JobShape {
            id: row.id,
            state: row.state.clone(),
            has_bar: row.progress.is_some(),
            owlish: true,
        }
    }

    fn running(progress: f64, detail: &str) -> JobRow {
        JobRow {
            id: 7,
            title: "clip.mkv".to_owned(),
            detail: detail.to_owned(),
            progress: Some(progress),
            state: State::Running,
            outbound: true,
        }
    }

    #[test]
    fn a_progress_tick_does_not_change_a_rows_shape() {
        // The property the queue panel's redraw rests on, and the reason the X
        // on a running transfer used to do nothing. The panel updates four
        // times a second; while the shape is unchanged the row's widgets are
        // written into rather than replaced, which is what lets a press and its
        // release reach the same button.
        //
        // If a field is ever added to `JobShape` that moves on a tick —
        // `progress` itself rather than `has_bar`, say — this fails, and the
        // buttons would silently become unclickable again.
        let before = running(0.10, "31 MB of 1.5 GB · 6.9 MB/s · about 4 min left");
        let after = running(0.75, "1.1 GB of 1.5 GB · 7.1 MB/s · about 1 min left");
        assert_eq!(shape_of(&before), shape_of(&after));
    }

    #[test]
    fn a_state_change_does_change_it() {
        // Pausing swaps the pause button for a resume button, so the row has to
        // be rebuilt — writing text into the old widgets would leave the wrong
        // buttons on screen.
        let mut paused = running(0.5, "paused");
        paused.state = State::Paused;
        assert_ne!(shape_of(&running(0.5, "going")), shape_of(&paused));
    }

    #[test]
    fn gaining_or_losing_the_bar_changes_it() {
        // A job whose total becomes known grows a progress bar, which is a
        // widget that was not there before.
        let mut unknown = running(0.5, "so far");
        unknown.progress = None;
        assert_ne!(shape_of(&running(0.5, "so far")), shape_of(&unknown));
    }
}

#[cfg(test)]
#[path = "../../owlery-transport/tests/support/walk_transport.rs"]
mod walk_fixture;
#[cfg(test)]
mod prefetch_tests {
    use super::*;
    #[test]
    fn transfer_scratch_stays_out_of_interactive_remote_walks() {
        let partial = Entry {
            name: ".owlery-upload-AbCd0123456789ef01234567.filepart".into(),
            len: 23,
            is_dir: false,
            mode: None,
            modified: None,
        };
        let personal = Entry {
            name: "work.filepart".into(),
            ..partial.clone()
        };
        let entries = vec![partial.clone(), personal];
        let found = walk_entries("/data", entries.clone(), None).unwrap();
        assert_eq!(found, [("work.filepart".into(), WalkKind::File(23, None))]);
        assert!(walk_entries("/data", entries, Some(vec![partial.name])).is_err());
    }

    #[test]
    fn a_walk_only_uses_selected_regular_names_and_their_current_facts() {
        let regular = Entry {
            name: "note".into(),
            len: 14,
            is_dir: false,
            mode: Some(0o100644),
            modified: Some(5),
        };
        let link = Entry {
            name: "link".into(),
            mode: Some(0o120777),
            ..regular.clone()
        };
        let entries = vec![regular.clone(), link];
        let selected = walk_entries("/root", entries.clone(), Some(vec!["note".into()])).unwrap();
        assert_eq!(selected, [("note".into(), WalkKind::File(14, Some(5)))]);
        assert!(walk_entries("/root", entries.clone(), Some(vec!["link".into()])).is_err());
        assert!(walk_entries("/root", entries.clone(), Some(vec!["gone".into()])).is_err());
        assert!(
            walk_entries("/root", entries, None).is_err(),
            "sync includes every name"
        );
        assert!(walk_entries("/root", vec![regular.clone(), regular], None).is_err());
    }

    #[tokio::test]
    async fn interactive_walk_batches_siblings_and_refuses_incomplete_trees() {
        for fail in [None, Some("/a/b".to_string())] {
            let trace = std::sync::Arc::default();
            let mut remote: Box<dyn owlery_transport::Transport> =
                Box::new(walk_fixture::WalkTransport {
                    trace: std::sync::Arc::clone(&trace),
                    fail: fail.clone(),
                    ..Default::default()
                });
            let mut found = Vec::new();
            let result = walk_remote(
                &mut remote,
                "/",
                Some(vec!["a".into()]),
                &mut Watch::none(),
                &mut |entry| found.push(entry.clone()),
            )
            .await;
            if fail.is_some() {
                assert!(matches!(result, Some(Halt::Incomplete(_))));
            } else {
                assert_eq!(result, None);
                assert!(found.iter().any(|entry| entry.rel == "a/b" && entry.is_dir));
            }
            let batches = trace.lock().unwrap();
            assert_eq!(batches[1].len(), 4);
            assert_eq!(batches[2].len(), 1, "cached siblings bound the next batch");
        }
    }
}

#[cfg(test)]
mod widget_tests {
    use super::*;
    use std::time::Duration;

    fn settle() {
        let until = std::time::Instant::now() + Duration::from_millis(250);
        while std::time::Instant::now() < until {
            while glib::MainContext::default().pending() {
                glib::MainContext::default().iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "creates GTK list rows. Use an isolated desktop"]
    fn a_late_listing_cannot_replace_a_newer_choice() {
        gtk4::init().expect("GTK display required");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let pane = Rc::new(new_pane(
            Side::Local,
            Box::new(LocalFs::new(runtime.handle().clone())),
        ));
        let (slow, first) = oneshot::channel();
        let (fast, second) = oneshot::channel();
        accept_listing(&pane, Navigation::Refresh, "/old".into(), |_| first);
        accept_listing(&pane, Navigation::Open, "/new".into(), |_| second);
        fast.send(Ok(("/new".into(), Vec::new()))).unwrap();
        settle();
        assert_eq!(pane.here(), "/new");
        slow.send(Ok(("/old".into(), Vec::new()))).unwrap();
        settle();
        assert_eq!(pane.here(), "/new");
    }

    fn test_window() -> (
        tokio::runtime::Runtime,
        ApplicationWindow,
        Rc<crate::tabs::Tabs>,
        Rc<Tab>,
    ) {
        gtk4::init().expect("GTK display required");
        let app = gtk4::Application::builder()
            .application_id("io.owlery.LifetimeTest")
            .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk4::gio::Cancellable>).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let rt = runtime.handle().clone();
        let window = ApplicationWindow::builder().application(&app).build();
        let tabs = crate::tabs::Tabs::install(&window, rt.clone(), None);
        let tab = tabs.open();
        window.present();
        (runtime, window, tabs, tab)
    }

    fn test_browser(tab: &Rc<Tab>, rt: &Handle) -> Rc<Browser> {
        let session = Session {
            rt: rt.clone(),
            transport: Arc::new(Mutex::new(None)),
        };
        present(
            tab,
            session,
            "example",
            None,
            "/folder".into(),
            &[],
            &Default::default(),
        );
        settle();
        assert_eq!(live().len(), 1);
        live().pop().unwrap()
    }

    #[test]
    #[ignore = "opens a tab and saves bookmarks. Use an isolated HOME and desktop"]
    fn navigating_an_open_tab_preserves_sites_imported_on_the_connect_sheet() {
        use crate::import::{self, Existing, Source};
        let path = Bookmarks::path().unwrap();
        assert!(!path.try_exists().unwrap(), "use an empty test profile");
        let (runtime, window, tabs, tab) = test_window();
        let browser = test_browser(&tab, runtime.handle());
        bookmark_here(&browser.remote);
        assert_eq!(browser.active_bookmark.get(), Some(0));

        let sites = import::from_filezilla(
            "<FileZilla3><Servers><Server><Host>files.example</Host><Port>21</Port>\
             <Protocol>0</Protocol><Name>Photos</Name></Server></Servers></FileZilla3>",
        )
        .unwrap();
        let plan = import::plan(Source::FileZilla, sites, Existing::default());
        assert_eq!(crate::connect::save_imported_bookmarks(&[plan]).unwrap(), 1);
        assert_eq!(Bookmarks::load(&path).0.items().len(), 2);
        render(&browser.remote, "/next", &[], false);
        remember_place(&browser.remote);
        let (saved, problem) = Bookmarks::load(&path);
        assert!(problem.is_none());
        assert_eq!(saved.items()[0].remote, "/next");
        assert_eq!(saved.items().len(), 2);
        assert_eq!(saved.items()[1].name, "Photos");
        tabs.shutdown();
        window.close();
    }

    #[test]
    #[ignore = "opens a pair of GTK panes. Use an isolated HOME and desktop"]
    fn a_drag_cannot_send_a_same_named_file_from_a_new_folder() {
        let (runtime, window, tabs, tab) = test_window();
        let browser = test_browser(&tab, runtime.handle());
        render(&browser.local, "/a", &[], false);
        let payload = drag::encode(
            "local",
            browser.tab_id,
            browser.local.folder_id.get(),
            &["report".into()],
        );
        render(&browser.local, "/b", &[], false);
        assert!(!dropped_from_a_pane(&browser.remote, &payload));
        assert!(browser.status.text().contains("folder changed"));
        tabs.shutdown();
        window.close();
    }

    #[test]
    #[ignore = "opens a pair of GTK panes. Use an isolated HOME and desktop"]
    fn a_second_step_follows_the_destination_still_being_opened() {
        let (runtime, window, tabs, tab) = test_window();
        let browser = test_browser(&tab, runtime.handle());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::create_dir(dir.path().join("b")).unwrap();
        render(&browser.local, dir.path().to_str().unwrap(), &[], false);
        browser.sync_browsing.set(true);
        // Both steps are issued before GTK can dispatch the first reply.
        follow_along(&browser.remote, "/server", "/server/a");
        follow_along(&browser.remote, "/server/a", "/server/a/b");
        settle();
        assert_eq!(Path::new(&browser.local.here()), dir.path().join("a/b"));
        tabs.shutdown();
        window.close();
    }

    #[test]
    #[ignore = "opens a window and writes workspace state. Use an isolated HOME and desktop"]
    fn queue_focus_and_actions_survive_history_and_a_finishing_job() {
        let (runtime, window, tabs, tab) = test_window();
        let browser = test_browser(&tab, runtime.handle());
        let mut job = JobView {
            id: 31,
            direction: "upload".into(),
            op: "upload".into(),
            host: "elsewhere".into(),
            target: "/work/alpha".into(),
            local: "/home/alpha".into(),
            remote: "/work/alpha".into(),
            state: "running".into(),
            detail: String::new(),
            bytes_done: 1,
            bytes_total: 3,
            bytes_per_second: 0,
            will_retry: false,
        };
        render_queue(&browser, std::slice::from_ref(&job));
        assert!(browser.cancel_all_button.is_visible());
        assert!(focus_queue_of(&browser));
        assert!(browser.queue_list.focus_child().is_some());
        browser.cancel_all_button.grab_focus();
        browser.cancel_all_button.emit_clicked();
        assert!(browser.cancel_armed.get());
        assert_eq!(browser.hint_scope.get(), None, "Enter no longer pauses");
        let first_hint = browser.hint_bar.first_child().unwrap();
        let label = first_hint
            .last_child()
            .unwrap()
            .downcast::<Label>()
            .unwrap();
        assert_eq!(label.text(), "Confirm cancellation");
        assert!(focus_queue_of(&browser));
        settle();
        assert!(
            !browser.cancel_armed.get(),
            "leaving must disarm Cancel all"
        );
        job.state = "done".into();
        render_queue(&browser, std::slice::from_ref(&job));
        let focused = browser.queue_list.focus_child().is_some();
        assert!(browser.clear_button.is_visible());
        browser.history_toggle.emit_clicked();
        assert!(!browser.clear_button.is_visible());
        browser.history_toggle.emit_clicked();
        assert!(
            browser.clear_button.is_visible(),
            "Clear finished disappeared until the next transfer"
        );
        assert!(focused, "losing focus prevents the next keyboard action");
        assert_eq!(browser.run_report.text(), "Finished.");
        let mut other = job.clone();
        other.id += 1;
        other.state = "running".into();
        assert!(focus_queue_of(&browser));
        render_queue(&browser, &[job.clone(), other.clone()]);
        let selected = browser.queue_list.selected_row().unwrap();
        assert_eq!(selected.index(), 1, "the running job is visible first");
        assert_eq!(job_at(&browser, selected.index()).unwrap().0, job.id);
        assert!(browser.queue_list.focus_child().is_some());
        other.state = "done".into();
        render_queue(&browser, &[job, other]);
        assert_eq!(browser.run_report.text(), "All 2 finished.");
        tabs.shutdown();
        window.close();
    }

    #[test]
    #[ignore = "opens GTK history rows. Use an isolated HOME and desktop"]
    fn history_keeps_a_focused_operation_through_progress_and_new_arrivals() {
        use owlery_daemon::service::OperationView;
        let (runtime, window, tabs, tab) = test_window();
        let browser = test_browser(&tab, runtime.handle());
        let op = |id| OperationView {
            id,
            at: 1,
            kind: "upload".into(),
            direction: "upload".into(),
            host: "site".into(),
            path: format!("/work/{id}"),
            from: format!("/files/{id}"),
            bytes: 1,
            state: "done".into(),
            detail: String::new(),
            undoable: true,
        };
        browser.history_toggle.emit_clicked();
        render_history(&browser, Vec::new(), true);
        assert!(browser.history_list.first_child().is_some());
        render_history(&browser, vec![op(2), op(1)], true);
        let list = &browser.history_list;
        let chosen = list.row_at_index(1).unwrap();
        list.select_row(Some(&chosen));
        chosen.grab_focus();
        render_history(&browser, vec![op(2), op(1)], false);
        assert_eq!(
            list.selected_row().unwrap(),
            chosen,
            "a tick replaced the row"
        );
        // The initial request was still in flight while the user chose
        // a cached row. Its late reply must not change what Enter undoes.
        render_history(&browser, vec![op(3), op(2), op(1)], true);
        assert_eq!(
            history_at(&browser, list.selected_row().unwrap().index()),
            Some(1),
            "a late initial reply redirected Undo"
        );
        render_history(&browser, vec![op(3), op(2), op(1)], false);
        assert_eq!(
            history_at(&browser, list.selected_row().unwrap().index()),
            Some(1)
        );
        assert!(list.focus_child().is_some());
        render_history(&browser, vec![op(3), op(2)], false);
        assert!(
            list.selected_row().is_none(),
            "never move Undo to a different operation"
        );
        assert!(focus_pane(&browser, Side::Remote));
        render_history(&browser, vec![op(4), op(3), op(2)], true);
        assert!(browser.remote.list.focus_child().is_some());
        tabs.shutdown();
        window.close();
    }

    #[test]
    #[ignore = "opens a window and writes workspace state. Use an isolated HOME and desktop"]
    fn replacing_a_screen_retires_the_browser_and_both_panes() {
        let (runtime, window, tabs, tab) = test_window();
        for _ in 0..2 {
            let browser = test_browser(&tab, runtime.handle());
            let generation = tab.generation();
            let old = Rc::downgrade(&browser);
            let local = Rc::downgrade(&browser.local);
            let remote = Rc::downgrade(&browser.remote);
            back_to_sheet(&browser.remote);
            assert!(!tab.is_current(generation));
            assert!(
                live().is_empty(),
                "a drop must never target the retired browser"
            );
            drop(browser);
            settle();
            assert!(old.upgrade().is_none(), "the old browser is still alive");
            assert!(local.upgrade().is_none() && remote.upgrade().is_none());
        }
        let old_tab = Rc::downgrade(&tab);
        tabs.shutdown();
        drop(tab);
        window.close();
        settle();
        assert!(old_tab.upgrade().is_none(), "the sheet kept its old tab");
    }

    /// Dragging the divider down must make the *list* taller, not the gap under
    /// it. The first draggable divider shipped with the panel's scroller not
    /// expanding, so a queue dragged from 110 to 300 pixels kept an 80-pixel
    /// list and gained a 185-pixel blank strip — every pixel the user asked for
    /// went to the panel's background. Nothing in the suite could see it: the
    /// widget was configured, the position was set, and only the allocation
    /// disagreed. So this asks the one question that catches it, which is how
    /// much of the panel the scroller actually got.
    #[test]
    #[ignore = "allocates real widgets; needs an idle GTK desktop"]
    fn dragging_the_queue_taller_makes_the_list_taller() {
        gtk4::init().expect("GTK display required");
        let panel = shell(&["queue-panel"]);
        let head = shell(&["queue-head"]);
        head.append(&text("TRANSFERS", &["section-label"]));
        panel.append(&head);
        let scroller = ScrolledWindow::new();
        shape_panel_scroller(&scroller);
        let jobs = ListBox::new();
        for _ in 0..3 {
            jobs.append(&text("a job", &["footnote"]));
        }
        scroller.set_child(Some(&jobs));
        panel.append(&scroller);

        let upper = shell(&[]);
        upper.set_vexpand(true);
        let split = gtk4::Paned::new(Orientation::Vertical);
        split.set_start_child(Some(&upper));
        split.set_end_child(Some(&panel));
        split.set_resize_start_child(true);
        split.set_resize_end_child(false);
        split.set_shrink_start_child(false);
        split.set_shrink_end_child(false);
        split.set_vexpand(true);

        let window = gtk4::Window::builder()
            .default_width(900)
            .default_height(620)
            .child(&split)
            .build();
        window.present();
        settle();

        let full = split.height();
        assert!(full > 400, "the split was never allocated ({full})");
        let wanted = 300;
        split.set_position(full - wanted);
        settle();

        let given = panel.height();
        assert!(
            given >= wanted - 4,
            "the divider gave the panel {given} of the {wanted} it was dragged to"
        );
        let head_height = head.height();
        assert!(
            scroller.height() >= given - head_height - 4,
            "the panel is {given} tall with a {head_height} head, and the list took \
             only {} of it — the rest is the blank strip this test exists for",
            scroller.height()
        );
        window.close();
    }
}

#[cfg(test)]
mod width_tests {
    use super::*;
    use std::time::Duration;
    #[test]
    #[ignore = "opens actual browser panes; needs an idle GTK desktop"]
    fn long_breadcrumbs_fit_a_1280_pixel_workspace() {
        gtk4::init().expect("GTK display required");
        let app = gtk4::Application::builder()
            .application_id("io.owlery.BrowserWidthTest")
            .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk4::gio::Cancellable>).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        crate::window::install_theme(&gtk4::gdk::Display::default().unwrap(), runtime.handle());
        let window = gtk4::ApplicationWindow::builder()
            .application(&app)
            .default_width(1200)
            .default_height(620)
            .build();
        window.add_css_class("owlery");
        let card = shell(&["card"]);
        let main = shell(&[]);
        main.set_orientation(Orientation::Horizontal);
        let side = shell(&["sidebar"]);
        let note = text(
            "Nothing saved yet. Ctrl+D saves where you are.",
            &["sidebar-note"],
        );
        note.set_wrap(true);
        side.append(&note);
        main.append(&side);
        let panes = shell(&["panes"]);
        panes.set_orientation(Orientation::Horizontal);
        panes.set_homogeneous(true);
        panes.set_hexpand(true);
        let mut widgets = Vec::new();
        for kind in [Side::Local, Side::Remote] {
            let pane = Rc::new(new_pane(
                kind,
                Box::new(LocalFs::new(runtime.handle().clone())),
            ));
            *pane.path.borrow_mut() = format!(
                "/home/user/{}/releases/{}/current",
                "long-project-name".repeat(8),
                "long-release-name".repeat(8)
            );
            let widget = pane_widget(&pane, "production-server-with-a-long-but-valid-alias");
            draw_crumbs(&pane);
            panes.append(&widget);
            widgets.push(widget);
        }
        main.append(&panes);
        card.append(&main);
        window.set_child(Some(&card));
        window.present();
        let until = std::time::Instant::now() + Duration::from_millis(250);
        while std::time::Instant::now() < until {
            while glib::MainContext::default().pending() {
                glib::MainContext::default().iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let minimum = card.measure(Orientation::Horizontal, -1).0;
        // 940, not the 1200 this asked for until 2026-09-18. The old ceiling
        // was loose enough that the window could demand 1260 and still pass —
        // which it did, for as long as it could not be tiled to half a
        // 1920-pixel screen. The number that matters is half a screen minus the
        // window manager's own margins, and this subtree is measured with the
        // bookmark sidebar *shown*, which is the expensive case.
        assert!(
            minimum <= 940,
            "browser content demands {minimum} logical pixels; half of a 1920 screen is 960"
        );
        assert!(
            window.width() <= 1280,
            "1280-pixel monitor cannot fit a {}-pixel browser",
            window.width()
        );
        for pane in widgets {
            let head = pane.first_child().unwrap();
            let copy = head.last_child().unwrap();
            let bounds = copy.compute_bounds(&pane).unwrap();
            assert!(
                bounds.x() >= 0.0 && bounds.x() + bounds.width() <= pane.width() as f32 + 1.0,
                "copy control clipped: {bounds:?}, pane width {}",
                pane.width()
            );
            assert!(copy.width() >= 20, "copy control collapsed");
        }
        window.close();
    }
}
