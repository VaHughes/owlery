// SPDX-License-Identifier: GPL-3.0-or-later

//! What Owlery did, in order.
//!
//! This is one of the things that separates Owlery from a
//! file manager with an SFTP tab: every get and put recorded as a readable
//! timeline. It has three jobs, and they are the same data seen three ways — an
//! audit log for the person who has to explain what changed on prod, the source
//! an undo restores from, and the view that answers "what did the agent
//! do on my server".
//!
//! **Append-only, one JSON object per line.** The same rule `known_hosts`
//! follows and for the same reason: a record that can be rewritten is a record
//! that can be quietly corrected, which is exactly the property an audit log
//! must not have. Lines are never edited in place, only added.
//!
//! A line that cannot be parsed is skipped rather than fatal. One bad write —
//! a full disk halfway through a line — must not make the whole history
//! unreadable, which is the same call `known_hosts` makes about malformed
//! entries.
//!
//! # The shape, and why it changed
//!
//! The first version of this file recorded transfers, and only transfers: a
//! direction, a local path and a remote path. Deletes do not fit that shape —
//! there is one path, and "upload" is not a word that describes removing a
//! file — and bolting optional fields onto a transfer-shaped record would have
//! left every reader working out which ones apply.
//!
//! So the record is now the shape *every* operation actually has: something
//! changed ([`Entry::path`]), on one machine ([`Entry::side`]), and it may have
//! come from somewhere ([`Entry::from`]). A transfer is that with both ends
//! filled in; a delete is that with one. An upload is `side: remote`, which is
//! the same fact `direction: upload` was carrying — the destination is on the
//! server — said in a way a delete can also say.
//!
//! **Lines written by the older version are still read.** Not politeness: the
//! daemon prunes kept versions the journal no longer mentions, so a format
//! change that quietly failed to parse would not merely hide someone's history,
//! it would delete the files that history was holding on to. [`Legacy`] is
//! tried when a line has no `path`, and converted.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{Read as _, Seek as _, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Roll the live file at about this size. Bounded growth without losing the
/// recent past: the old file becomes `journal.1.jsonl` and one generation is
/// kept, so a busy daemon cannot fill a disk and yesterday is still readable.
const ROLL_AT_BYTES: u64 = 4 * 1024 * 1024;

/// Which machine a path is on.
///
/// The discriminator every kind of operation shares. A transfer's side is where
/// it *landed* — which is what an undo has to act on — and a delete's is simply
/// where the file was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Local,
    Remote,
}

/// What sort of thing happened.
///
/// `Transfer` is the default so that lines written before there was anything
/// else — every line in an existing journal — still mean what they meant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Transfer,
    Delete,
    /// A directory that was removed. Distinct from [`Kind::Delete`] because the
    /// two are put back by opposite means — a file needs the copy we kept, a
    /// directory needs only to be made again.
    #[serde(rename = "removefolder")]
    RemoveFolder,
    /// Bytes went to the other machine and the original was removed.
    ///
    /// Not a transfer and a delete recorded separately: those two lines could
    /// be read as "a copy, and also something was deleted", which is a
    /// materially different account of what happened to a file. One line says
    /// the file is in one place and it is now somewhere else.
    Move,
    Rename,
    /// A directory the user asked for. Recorded because an audit log that omits
    /// "and it created these directories" is not an account of what changed.
    #[serde(rename = "newfolder")]
    NewFolder,
}

/// Which way a transfer went.
///
/// Derived from [`Side`] rather than stored: kept because "upload" and
/// "download" are the words a person reads, and losing them at the boundary
/// would make the history panel say `remote` at someone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Upload,
    Download,
}

/// How it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Outcome {
    Done,
    Failed {
        reason: String,
    },
    /// The server may have committed the operation before the reply was lost.
    /// A retained version is recoverable, but only under a free name.
    Unconfirmed {
        reason: String,
    },
}

/// One thing that happened.
///
/// Flat and made of primitives on purpose: this is a file other tools will read
/// — and that a person may read with `less` — long after the code that wrote it
/// has changed shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: u64,
    /// Unix seconds. Not a formatted string: formatting is the reader's
    /// business, and a timestamp written in one locale and read in another is a
    /// bug waiting for a plane ticket.
    pub at: u64,
    #[serde(default)]
    pub kind: Kind,
    /// Which machine [`Entry::path`] is on.
    pub side: Side,
    pub host: String,
    /// The thing that changed: where a transfer landed, what was deleted, the
    /// new name of a rename, the directory that was made.
    pub path: String,
    /// Where it came from — the other end of a transfer, or the previous name
    /// of a rename. Absent for a delete and for a new folder, which have no
    /// other end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default)]
    pub bytes: u64,
    pub outcome: Outcome,
    /// Identifier of the snapshot holding what this operation took away — the
    /// file it overwrote, or the file it deleted — when there was one and it
    /// was small enough to keep.
    ///
    /// The field that makes undo possible for the two kinds that destroy
    /// something. `None` means there is nothing to put back, either because
    /// nothing was there or because it was over the size limit — and the second
    /// case is why the queue says so at the time rather than letting the user
    /// discover it from a missing button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<String>,
}

impl Entry {
    /// Whether this can be reversed, and by what means.
    ///
    /// The three answers are genuinely different work, which is why this is an
    /// enum and not a bool: putting back a kept copy, renaming something back,
    /// and removing a directory share nothing but the button that starts them.
    #[must_use]
    pub fn undo(&self) -> Option<Undo> {
        if matches!(self.outcome, Outcome::Unconfirmed { .. })
            && matches!(self.kind, Kind::Delete | Kind::Transfer)
        {
            return self
                .replaced
                .clone()
                .map(|snapshot| Undo::Restore { snapshot });
        }
        if self.outcome != Outcome::Done {
            // Still history — "we tried and it did not work" is exactly what an
            // audit log is for — but nothing changed, so there is nothing to
            // reverse.
            return None;
        }
        match self.kind {
            // Both destroyed something. Reversing them means having kept it.
            Kind::Transfer | Kind::Delete => self
                .replaced
                .clone()
                .map(|snapshot| Undo::Restore { snapshot }),
            // An empty directory has no contents to have kept, so putting it
            // back is making it again.
            Kind::RemoveFolder => Some(Undo::MakeDir),
            // Send it back where it came from. Nothing needed keeping: the
            // bytes were never destroyed, only relocated — which is the whole
            // reason a move is cheaper to reverse than a delete.
            Kind::Move => self.from.clone().map(|to| Undo::MoveBack { to }),
            // Nothing was destroyed and nothing was copied: the file is still
            // there under the other name.
            Kind::Rename => self.from.clone().map(|to| Undo::RenameBack { to }),
            // Removing it again. Needs nothing kept, and refuses of its own
            // accord if anything has been put inside it since.
            Kind::NewFolder => Some(Undo::RemoveDir),
        }
    }

    /// Whether this entry can be undone at all.
    #[must_use]
    pub fn is_undoable(&self) -> bool {
        self.undo().is_some()
    }

    /// Which way a transfer went, or `None` for the kinds that have no way.
    #[must_use]
    pub fn direction(&self) -> Option<Direction> {
        match (self.kind, self.side) {
            (Kind::Transfer, Side::Remote) => Some(Direction::Upload),
            (Kind::Transfer, Side::Local) => Some(Direction::Download),
            _ => None,
        }
    }
}

/// How a particular operation is reversed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Undo {
    /// Put the kept copy back at [`Entry::path`].
    Restore { snapshot: String },
    /// Rename [`Entry::path`] back to this.
    RenameBack { to: String },
    /// Remove the directory at [`Entry::path`], if it is still empty.
    RemoveDir,
    /// Make the directory at [`Entry::path`] again.
    MakeDir,
    /// Move [`Entry::path`] back to this, which is on the other machine.
    MoveBack { to: String },
}

/// The log on disk.
pub struct Journal {
    path: PathBuf,
    next_id: u64,
    /// The last full read, and what both files looked like when it was made.
    ///
    /// Every history call used to read and parse both generations — up to
    /// 8 MiB of JSON — under the journal's lock, which the engine's `record`
    /// waits on (2026-12-09). Keyed on the files' size and time rather than
    /// cleared only by `record`, so a line appended by anything else still
    /// shows.
    cache: std::sync::Mutex<Option<(FilesSeen, std::sync::Arc<Read>)>>,
}

/// Size and modification time of the live file and the archive.
type FilesSeen = [Option<(u64, std::time::SystemTime)>; 2];

impl Journal {
    /// Open (or start) the journal at `path`.
    ///
    /// Ids continue from what is already there, so they stay unique across
    /// restarts — an undo referring to "operation 41" must not find two.
    pub fn open(path: PathBuf) -> Journal {
        // Across both generations: a daemon that died between the roll and the
        // first append into the new file would otherwise restart ids at 1, and
        // an undo naming "operation 41" would find two.
        //
        // Including the ids of lines too torn to parse (see [`leading_id`]).
        let next_id = read_both(&path).max_id + 1;
        Journal {
            path,
            next_id,
            cache: std::sync::Mutex::new(None),
        }
    }

    /// Record one operation and hand back the id it was given.
    ///
    /// A failed write is reported but never propagated as a transfer failure:
    /// the bytes moved either way, and refusing to admit it would be a worse
    /// outcome than a gap in the log.
    pub fn record(&mut self, entry: NewEntry) -> u64 {
        let id = self.next_id;
        self.try_record(entry).unwrap_or(id)
    }

    /// A queued replacement may release its durable snapshot reference
    /// only when this succeeds. On failure the job must never be replayed.
    pub(crate) fn try_record(&mut self, entry: NewEntry) -> std::io::Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let entry = Entry {
            id,
            at: now(),
            kind: entry.kind,
            side: entry.side,
            host: entry.host,
            path: entry.path,
            from: entry.from,
            bytes: entry.bytes,
            outcome: entry.outcome,
            replaced: entry.replaced,
        };

        if let Err(e) = self.append(&entry) {
            tracing::warn!(id, "could not write to the journal: {e}");
            return Err(e);
        }
        Ok(id)
    }

    fn append(&self, entry: &Entry) -> std::io::Result<()> {
        self.roll_if_large();
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&self.path)?;
        let line = serde_json::to_string(entry)?;
        // Start on a line of our own. A write torn by a full disk ends without
        // its newline, and appending straight after it joined this entry onto
        // the torn one, so the first operation after the disk was freed was
        // lost as well.
        let after_torn = file.seek(SeekFrom::End(0))? > 0 && {
            let mut last = [0u8];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
            last[0] != b'\n'
        };
        let lead = if after_torn { "\n" } else { "" };
        // One write, newline included: a line split across two write calls is a
        // line another reader can catch half-finished.
        file.write_all(format!("{lead}{line}\n").as_bytes())?;
        file.sync_data()
    }

    /// Move the live file aside once it gets large, keeping one generation.
    fn roll_if_large(&self) {
        let Ok(meta) = std::fs::metadata(&self.path) else {
            return;
        };
        if meta.len() < ROLL_AT_BYTES {
            return;
        }
        let archive = archive_of(&self.path);
        if let Err(e) = std::fs::rename(&self.path, &archive) {
            tracing::warn!("could not roll the journal: {e}");
        }
    }

    /// Every kept version the journal refers to, or `None` when it cannot
    /// know.
    ///
    /// `None` when a line could not be parsed or a generation could not be
    /// read: that line may have been the only mention of a kept version, so
    /// "nothing refers to it" is a claim the journal can no longer make. The
    /// caller then prunes by age alone ([`crate::snapshot::Store::prune`]).
    #[must_use]
    pub fn referenced_snapshots(&self) -> Option<HashSet<String>> {
        let read = self.read();
        read.clean.then(|| {
            read.entries
                .iter()
                .filter_map(|e| e.replaced.clone())
                .collect()
        })
    }

    /// A crash can occur after sending a request but before its journal
    /// entry. Each kept version has its own id, so repeated starts and a
    /// crash after the append cannot duplicate the recovery action.
    pub fn recover_requests(&mut self, queue: &crate::queue::Queue) {
        let mut known: HashSet<_> = self
            .read()
            .entries
            .iter()
            .filter_map(|e| e.replaced.clone())
            .collect();
        for job in queue.jobs().filter(|j| j.dispatched) {
            let (Some(snapshot), crate::queue::JobState::Failed { reason }) =
                (&job.kept_earlier, &job.state)
            else {
                continue;
            };
            if !known.insert(snapshot.clone()) {
                continue;
            }
            let entry = match &job.op {
                crate::queue::Op::Delete => {
                    NewEntry::delete(Side::Remote, job.host.clone(), job.remote.clone())
                }
                crate::queue::Op::Transfer { direction, .. } => {
                    let local = job.local.to_string_lossy().into_owned();
                    let (side, to, from) = match direction {
                        crate::queue::Direction::Upload => {
                            (Side::Remote, job.remote.clone(), local)
                        }
                        crate::queue::Direction::Download => {
                            (Side::Local, local, job.remote.clone())
                        }
                    };
                    NewEntry::transfer(side, job.host.clone(), to, from)
                }
                _ => continue,
            };
            self.record(
                entry
                    .bytes(job.bytes_done)
                    .keeping(Some(snapshot.clone()))
                    .outcome(Outcome::Unconfirmed {
                        reason: reason.clone(),
                    }),
            );
        }
    }

    /// Both generations, from the cache when neither file has changed.
    fn read(&self) -> std::sync::Arc<Read> {
        let seen = |p: &Path| {
            std::fs::metadata(p)
                .ok()
                .and_then(|m| Some((m.len(), m.modified().ok()?)))
        };
        let now: FilesSeen = [seen(&self.path), seen(&archive_of(&self.path))];
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((was, read)) = cache.as_ref() {
            if *was == now {
                return std::sync::Arc::clone(read);
            }
        }
        let read = std::sync::Arc::new(read_both(&self.path));
        *cache = Some((now, std::sync::Arc::clone(&read)));
        read
    }

    /// Every entry, oldest first.
    #[must_use]
    pub fn entries(&self) -> Vec<Entry> {
        self.read().entries.clone()
    }

    /// The most recent `limit` entries, newest first — the order a history view
    /// wants, and the only order in which "the last thing I did" is at the top.
    #[must_use]
    pub fn recent(&self, limit: usize) -> Vec<Entry> {
        self.read()
            .entries
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }

    /// The newest entry that could be undone, if there is one.
    #[must_use]
    pub fn last_undoable(&self) -> Option<Entry> {
        self.read()
            .entries
            .iter()
            .rev()
            .find(|e| e.is_undoable())
            .cloned()
    }

    /// One entry by id.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<Entry> {
        self.read().entries.iter().find(|e| e.id == id).cloned()
    }
}

/// The fields a caller supplies; `id` and `at` are the journal's to assign.
///
/// Built through the constructors below rather than as a literal, so a delete
/// cannot end up carrying a `from` it has no meaning for, and a transfer cannot
/// be recorded without saying which end it landed on.
pub struct NewEntry {
    pub kind: Kind,
    pub side: Side,
    pub host: String,
    pub path: String,
    pub from: Option<String>,
    pub bytes: u64,
    pub outcome: Outcome,
    pub replaced: Option<String>,
}

impl NewEntry {
    /// A transfer that landed on `side`, coming from `from`.
    #[must_use]
    pub fn transfer(side: Side, host: String, path: String, from: String) -> NewEntry {
        NewEntry {
            kind: Kind::Transfer,
            side,
            host,
            path,
            from: Some(from),
            bytes: 0,
            outcome: Outcome::Done,
            replaced: None,
        }
    }

    /// A file that was removed.
    #[must_use]
    pub fn delete(side: Side, host: String, path: String) -> NewEntry {
        NewEntry {
            kind: Kind::Delete,
            side,
            host,
            path,
            from: None,
            bytes: 0,
            outcome: Outcome::Done,
            replaced: None,
        }
    }

    /// A directory that was removed.
    #[must_use]
    pub fn remove_folder(side: Side, host: String, path: String) -> NewEntry {
        NewEntry {
            kind: Kind::RemoveFolder,
            side,
            host,
            path,
            from: None,
            bytes: 0,
            outcome: Outcome::Done,
            replaced: None,
        }
    }

    /// A file that went to the other machine, leaving nothing behind.
    #[must_use]
    pub fn moved(side: Side, host: String, from: String, path: String) -> NewEntry {
        NewEntry {
            kind: Kind::Move,
            side,
            host,
            path,
            from: Some(from),
            bytes: 0,
            outcome: Outcome::Done,
            replaced: None,
        }
    }

    /// Something that is now called `path` and used to be called `from`.
    #[must_use]
    pub fn rename(side: Side, host: String, from: String, path: String) -> NewEntry {
        NewEntry {
            kind: Kind::Rename,
            side,
            host,
            path,
            from: Some(from),
            bytes: 0,
            outcome: Outcome::Done,
            replaced: None,
        }
    }

    /// A directory the user asked to be created.
    #[must_use]
    pub fn new_folder(side: Side, host: String, path: String) -> NewEntry {
        NewEntry {
            kind: Kind::NewFolder,
            side,
            host,
            path,
            from: None,
            bytes: 0,
            outcome: Outcome::Done,
            replaced: None,
        }
    }

    /// How much moved, or how much was taken away.
    #[must_use]
    pub fn bytes(mut self, bytes: u64) -> NewEntry {
        self.bytes = bytes;
        self
    }

    /// The snapshot holding what this took away.
    #[must_use]
    pub fn keeping(mut self, snapshot: Option<String>) -> NewEntry {
        self.replaced = snapshot;
        self
    }

    /// It did not work, and this is why.
    #[must_use]
    pub fn failed(mut self, reason: String) -> NewEntry {
        self.outcome = Outcome::Failed { reason };
        self
    }

    /// It did or did not work, decided elsewhere.
    #[must_use]
    pub fn outcome(mut self, outcome: Outcome) -> NewEntry {
        self.outcome = outcome;
        self
    }
}

/// What reading the journal found, and whether that is the whole story.
#[derive(Debug, Default)]
struct Read {
    /// Every line that parsed, oldest first.
    entries: Vec<Entry>,
    /// False when a line could not be parsed or a generation could not be read.
    /// The entries are still right, but the journal can no longer say what it
    /// does *not* mention, which is the question pruning asks.
    clean: bool,
    /// The highest id seen anywhere, including on lines too torn to parse.
    max_id: u64,
}

/// Both generations, oldest first.
///
/// The archive **and** the live file. Reading only the live one meant that the
/// moment the journal rolled, every earlier operation vanished from the history
/// panel and stopped being undoable — and the next startup pruned their kept
/// versions, because the "still referenced" set was built from the same partial
/// read. A roll is housekeeping; it should not be indistinguishable from a
/// deletion.
fn read_both(path: &Path) -> Read {
    let mut out = read_one(&archive_of(path));
    let live = read_one(path);
    out.entries.extend(live.entries);
    out.clean &= live.clean;
    out.max_id = out.max_id.max(live.max_id);
    out
}

fn read_one(path: &Path) -> Read {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        // No journal yet is an empty history, not an error: it is what a fresh
        // install looks like, and what a never-rolled one looks like too.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Read {
                clean: true,
                ..Read::default()
            };
        }
        // Anything else is a history we could not read, which is not the same
        // as an empty one. Treating it as empty pruned every kept version at
        // startup and restarted ids at 1.
        Err(e) => {
            tracing::warn!("could not read the journal at {}: {e}", path.display());
            return Read::default();
        }
    };
    let mut out = Read {
        clean: true,
        ..Read::default()
    };
    // Split on bytes, not with `BufRead::lines`. That returns an error for a line
    // that is not UTF-8, and the reader used to stop there, so a write torn in
    // the middle of a multibyte character hid every operation after it.
    for raw in bytes.split(|b| *b == b'\n') {
        if raw.is_empty() {
            continue;
        }
        // A line that will not parse is skipped. One torn write must not make
        // the whole history unreadable.
        match std::str::from_utf8(raw).ok().and_then(parse) {
            Some(entry) => {
                out.max_id = out.max_id.max(entry.id);
                out.entries.push(entry);
            }
            None => {
                out.clean = false;
                if let Some(id) = leading_id(raw) {
                    out.max_id = out.max_id.max(id);
                }
            }
        }
    }
    out
}

/// The id at the start of a line too damaged to parse.
///
/// Every line is written with `id` first (it is the first field of [`Entry`]),
/// so a write torn after the id still says which id it was given. That id was
/// already handed to a caller and maybe shown in a history panel, so it must
/// not be given out again.
fn leading_id(raw: &[u8]) -> Option<u64> {
    let digits = raw.strip_prefix(b"{\"id\":")?;
    let end = digits.iter().position(|b| !b.is_ascii_digit())?;
    std::str::from_utf8(&digits[..end]).ok()?.parse().ok()
}

/// One line, in whichever shape it was written.
///
/// Current first, then the transfer-only shape the first version wrote. The two
/// are told apart by required fields rather than by a version number: a current
/// line has `path` and `side`, a legacy one has `local`, `remote` and
/// `direction`, and neither parses as the other.
fn parse(line: &str) -> Option<Entry> {
    if let Ok(entry) = serde_json::from_str::<Entry>(line) {
        return Some(entry);
    }
    serde_json::from_str::<Legacy>(line).ok().map(Entry::from)
}

/// The shape the first version of the journal wrote.
///
/// Read-only and never written again. It exists because the daemon prunes kept
/// versions that the journal no longer mentions: a format change that silently
/// dropped these lines would not just hide history, it would delete the files
/// that history was holding on to.
#[derive(Debug, Deserialize)]
struct Legacy {
    id: u64,
    at: u64,
    direction: Direction,
    host: String,
    local: PathBuf,
    remote: String,
    #[serde(default)]
    bytes: u64,
    outcome: Outcome,
    #[serde(default)]
    replaced: Option<String>,
}

impl From<Legacy> for Entry {
    fn from(l: Legacy) -> Entry {
        let local = l.local.to_string_lossy().into_owned();
        // `direction` said which end the bytes landed on, which is exactly what
        // `side` says — so the conversion loses nothing.
        let (side, path, from) = match l.direction {
            Direction::Upload => (Side::Remote, l.remote, local),
            Direction::Download => (Side::Local, local, l.remote),
        };
        Entry {
            id: l.id,
            at: l.at,
            kind: Kind::Transfer,
            side,
            host: l.host,
            path,
            from: Some(from),
            bytes: l.bytes,
            outcome: l.outcome,
            replaced: l.replaced,
        }
    }
}

/// Where the previous generation lives.
fn archive_of(path: &Path) -> PathBuf {
    path.with_extension("1.jsonl")
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Where the journal lives: beside the queue, in state.
///
/// State, not cache: it is a record of what happened to someone's files, and a
/// cache cleaner is entitled to delete a cache.
pub fn journal_path() -> anyhow::Result<PathBuf> {
    Ok(crate::service::state_dir()?.join("journal.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upload(remote: &str, replaced: Option<&str>) -> NewEntry {
        NewEntry::transfer(
            Side::Remote,
            "prod".to_owned(),
            remote.to_owned(),
            "/home/u/app.js".to_owned(),
        )
        .bytes(2400)
        .keeping(replaced.map(str::to_owned))
    }

    fn download(local: &str, replaced: Option<&str>) -> NewEntry {
        NewEntry::transfer(
            Side::Local,
            "prod".to_owned(),
            local.to_owned(),
            "/srv/app.js".to_owned(),
        )
        .bytes(2400)
        .keeping(replaced.map(str::to_owned))
    }

    fn journal(dir: &tempfile::TempDir) -> Journal {
        Journal::open(dir.path().join("journal.jsonl"))
    }

    #[test]
    fn entries_come_back_in_the_order_they_happened() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        j.record(upload("/srv/a", None));
        j.record(download("/home/u/b", None));

        let all = j.entries();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].path, "/srv/a");
        assert_eq!(all[1].path, "/home/u/b");
        assert!(all[0].at > 0, "an entry without a time is not a record");
    }

    #[test]
    fn recent_is_newest_first_because_that_is_what_a_history_shows() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        for i in 0..5 {
            j.record(upload(&format!("/srv/{i}"), None));
        }
        let recent = j.recent(2);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].path, "/srv/4", "the last thing done is on top");
        assert_eq!(recent[1].path, "/srv/3");
    }

    #[test]
    fn ids_keep_counting_across_a_restart() {
        // An undo refers to an operation by id. Two operations sharing one is a
        // restore that puts back the wrong file.
        let dir = tempfile::tempdir().unwrap();
        {
            let mut j = journal(&dir);
            j.record(upload("/srv/a", None));
            j.record(upload("/srv/b", None));
        }
        let mut reopened = journal(&dir);
        let id = reopened.record(upload("/srv/c", None));
        assert_eq!(id, 3);
        let ids: Vec<u64> = reopened.entries().iter().map(|e| e.id).collect();
        assert_eq!(ids, [1, 2, 3]);
    }

    #[test]
    fn appending_never_disturbs_what_is_already_written() {
        // The audit-log property. A record that can be rewritten is a record
        // that can be quietly corrected.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut j = Journal::open(path.clone());
        j.record(upload("/srv/a", None));
        let before = std::fs::read(&path).unwrap();

        j.record(upload("/srv/b", None));
        let after = std::fs::read(&path).unwrap();
        assert!(
            after.starts_with(&before),
            "the earlier bytes must still be there, unchanged"
        );
    }

    #[test]
    fn a_torn_line_is_skipped_rather_than_ruining_the_history() {
        // A full disk mid-write should cost one entry, not all of them.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut j = Journal::open(path.clone());
        j.record(upload("/srv/a", None));

        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"id\":2,\"at\":1,\"kin\n").unwrap();
        drop(f);

        let mut j = Journal::open(path);
        j.record(upload("/srv/c", None));
        let all = j.entries();
        assert_eq!(all.len(), 2, "the good lines survive: {all:?}");
        assert_eq!(all[0].path, "/srv/a");
        assert_eq!(all[1].path, "/srv/c");
    }

    #[test]
    fn a_torn_line_with_no_newline_does_not_swallow_the_next_entry() {
        // What a full disk really leaves: the write stops part-way and the
        // newline never arrives. The next append used to land on the same line,
        // so the first operation after the disk was freed vanished as well.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut j = Journal::open(path.clone());
        j.record(upload("/srv/a", None));
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"id\":2,\"at\":1,\"kin").unwrap();
        drop(f);

        let mut j = Journal::open(path);
        j.record(upload("/srv/c", Some("snap-c")));
        let paths: Vec<_> = j.entries().into_iter().map(|e| e.path).collect();
        assert_eq!(paths, ["/srv/a", "/srv/c"]);
    }

    #[test]
    fn a_line_cut_inside_a_multibyte_character_does_not_end_the_history() {
        // `BufRead::lines` returns an error for a line that is not UTF-8, and
        // the reader stopped at the first error. A torn write that ended in the
        // middle of a two-byte `é` therefore hid every later operation: the
        // history stopped changing, nothing new could be undone, and the next
        // startup pruned the kept versions behind them.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut j = Journal::open(path.clone());
        j.record(upload("/srv/a", Some("snap-a")));
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"id\":2,\"path\":\"/srv/R\xc3").unwrap();
        drop(f);

        let mut j = Journal::open(path.clone());
        let id = j.record(upload("/srv/R\u{e9}sum\u{e9}.pdf", Some("snap-r")));
        assert!(id > 2, "an id the torn line may already hold: {id}");
        let after = j.record(upload("/srv/z", None));

        let paths: Vec<_> = j.entries().into_iter().map(|e| e.path).collect();
        assert_eq!(paths, ["/srv/a", "/srv/R\u{e9}sum\u{e9}.pdf", "/srv/z"]);
        assert!(
            Journal::open(path).next_id > after,
            "ids must keep climbing past everything on disk"
        );
    }

    #[test]
    fn the_id_of_a_torn_line_is_never_given_out_again() {
        // The torn line cannot be parsed, but its id was handed to a caller
        // (and shown in a history panel) before the disk filled. Giving it out a
        // second time would let an undo of one operation find the other.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut j = Journal::open(path.clone());
        j.record(upload("/srv/a", None));
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"id\":41,\"at\":1,\"kin").unwrap();
        drop(f);
        assert_eq!(Journal::open(path).next_id, 42);
    }

    #[test]
    fn a_clean_journal_names_every_kept_version_it_refers_to() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut j = Journal::open(path);
        j.record(upload("/srv/a", Some("snap-a")));
        j.record(upload("/srv/b", None));
        let referenced = j.referenced_snapshots().expect("a clean read");
        assert_eq!(referenced, HashSet::from(["snap-a".to_owned()]));
    }

    #[test]
    fn a_damaged_journal_cannot_say_what_is_unreferenced() {
        // A line that will not parse may be the only mention of a kept version.
        // "Not referenced" is then something the journal cannot know, and the
        // prune that asks has to fall back to age alone.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut j = Journal::open(path.clone());
        j.record(upload("/srv/a", Some("snap-a")));
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"id\":2,\"replaced\":\"snap-b\",\"pa\n")
            .unwrap();
        drop(f);
        assert_eq!(Journal::open(path).referenced_snapshots(), None);
    }

    #[test]
    fn an_unreadable_journal_is_not_an_empty_one() {
        // Only "not found" means a fresh install. Any other failure to open
        // (permissions, an I/O error) used to read as an empty history, and the
        // startup prune then deleted every kept version and ids restarted at 1.
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut j = Journal::open(path.clone());
        j.record(upload("/srv/a", Some("snap-a")));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&path).is_ok() {
            // Running as root, where permissions do not refuse anything.
            return;
        }
        let j = Journal::open(path.clone());
        assert_eq!(j.referenced_snapshots(), None);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn no_journal_at_all_is_a_clean_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(dir.path().join("journal.jsonl"));
        assert_eq!(j.referenced_snapshots(), Some(HashSet::new()));
    }

    #[test]
    fn a_rolled_journal_keeps_its_history_and_its_ids() {
        // Rolling is housekeeping. Before both generations were read, the moment
        // the file rolled every earlier operation vanished from the history and
        // stopped being undoable — and the next startup pruned their kept
        // versions, because the "still referenced" set came from the same
        // partial read.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut j = Journal::open(path.clone());
        j.record(upload("/srv/old", Some("snap-1")));
        j.record(upload("/srv/older", Some("snap-2")));

        // Simulate the roll the size cap performs.
        std::fs::rename(&path, dir.path().join("journal.1.jsonl")).unwrap();

        let mut j = Journal::open(path);
        assert_eq!(
            j.entries().len(),
            2,
            "the archived generation is still history"
        );
        assert!(
            j.last_undoable().is_some(),
            "and what it replaced can still be put back"
        );
        // Ids continue rather than restarting, so no two operations share one.
        assert_eq!(j.record(upload("/srv/new", None)), 3);
        let ids: Vec<u64> = j.entries().iter().map(|e| e.id).collect();
        assert_eq!(ids, [1, 2, 3]);
    }

    #[test]
    fn no_journal_yet_is_an_empty_history_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(dir.path().join("nothing-here.jsonl"));
        assert!(j.entries().is_empty());
        assert!(j.recent(10).is_empty());
        assert_eq!(j.last_undoable(), None);
    }

    // ---- what can be undone, and how ---------------------------------------

    #[test]
    fn only_a_transfer_that_replaced_something_can_be_undone() {
        // Undo puts back what was there. A transfer that overwrote nothing has
        // nothing to put back, and offering it would mean deleting a file the
        // user never asked to lose.
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        j.record(upload("/srv/fresh", None));
        assert_eq!(j.last_undoable(), None);

        j.record(upload("/srv/replaced", Some("snap-1")));
        let undoable = j.last_undoable().expect("the second one replaced a file");
        assert_eq!(undoable.path, "/srv/replaced");
        assert_eq!(
            undoable.undo(),
            Some(Undo::Restore {
                snapshot: "snap-1".to_owned()
            })
        );
    }

    #[test]
    fn a_delete_is_undone_by_putting_the_kept_copy_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        let id = j.record(
            NewEntry::delete(Side::Remote, "prod".to_owned(), "/srv/gone.txt".to_owned())
                .bytes(900)
                .keeping(Some("snap-7".to_owned())),
        );

        let e = j.get(id).expect("recorded");
        assert_eq!(e.kind, Kind::Delete);
        assert_eq!(e.from, None, "a delete has no other end");
        assert_eq!(
            e.undo(),
            Some(Undo::Restore {
                snapshot: "snap-7".to_owned()
            })
        );
    }

    #[test]
    fn a_delete_of_something_too_large_to_keep_is_recorded_and_not_undoable() {
        // The alternative — an Undo button on a row with nothing behind it — is
        // the failure the size ceiling exists to be honest about.
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        let id = j.record(
            NewEntry::delete(
                Side::Local,
                "prod".to_owned(),
                "/home/u/dump.sql".to_owned(),
            )
            .bytes(9_000_000_000)
            .keeping(None),
        );

        let e = j.get(id).expect("recorded");
        assert!(
            !e.is_undoable(),
            "nothing was kept, so nothing can be put back"
        );
        assert_eq!(e.bytes, 9_000_000_000, "but it is still in the history");
    }

    #[test]
    fn a_move_is_one_line_and_is_undone_by_moving_back() {
        // Not a transfer plus a delete. Two lines would read as "a copy was
        // made, and separately something was deleted" — a different account of
        // what happened to the file — and would offer two undos, one of which
        // leaves it in both places.
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        let id = j.record(
            NewEntry::moved(
                Side::Remote,
                "prod".to_owned(),
                "/home/u/app.js".to_owned(),
                "/srv/app.js".to_owned(),
            )
            .bytes(2400),
        );

        let e = j.get(id).expect("recorded");
        assert_eq!(e.kind, Kind::Move);
        assert_eq!(e.side, Side::Remote, "where it ended up");
        assert_eq!(e.path, "/srv/app.js");
        assert_eq!(e.from.as_deref(), Some("/home/u/app.js"), "where it was");
        assert_eq!(
            e.undo(),
            Some(Undo::MoveBack {
                to: "/home/u/app.js".to_owned()
            })
        );
        assert_eq!(j.entries().len(), 1, "one operation, one line");
    }

    #[test]
    fn a_move_needs_nothing_kept_to_be_reversible() {
        // The cheap reversal, and the reason a move is not a delete: the bytes
        // were never destroyed, only relocated, so there is nothing to have
        // copied aside.
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        let id = j.record(NewEntry::moved(
            Side::Local,
            "prod".to_owned(),
            "/srv/app.js".to_owned(),
            "/home/u/app.js".to_owned(),
        ));
        let e = j.get(id).unwrap();
        assert_eq!(e.replaced, None);
        assert!(e.is_undoable());
    }

    #[test]
    fn a_move_that_failed_is_not_undoable() {
        // "We tried to move it" and "it is somewhere else now" are different
        // facts, and only the second one has anything to reverse.
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        j.record(
            NewEntry::moved(
                Side::Remote,
                "prod".to_owned(),
                "/home/u/a".to_owned(),
                "/srv/a".to_owned(),
            )
            .failed("permission denied".to_owned()),
        );
        assert_eq!(j.last_undoable(), None);
    }

    #[test]
    fn a_rename_is_undone_by_renaming_back_and_needs_nothing_kept() {
        // The one reversal that costs no disk: the file never moved, so undo is
        // the same operation in the other direction.
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        let id = j.record(NewEntry::rename(
            Side::Remote,
            "prod".to_owned(),
            "/srv/old-name.txt".to_owned(),
            "/srv/new-name.txt".to_owned(),
        ));

        let e = j.get(id).expect("recorded");
        assert_eq!(e.path, "/srv/new-name.txt", "the name it has now");
        assert_eq!(
            e.undo(),
            Some(Undo::RenameBack {
                to: "/srv/old-name.txt".to_owned()
            }),
            "and undo is renaming it back, with no snapshot involved"
        );
        assert_eq!(e.replaced, None);
    }

    #[test]
    fn a_new_folder_is_undone_by_removing_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        let id = j.record(NewEntry::new_folder(
            Side::Remote,
            "prod".to_owned(),
            "/srv/releases/v2".to_owned(),
        ));
        assert_eq!(j.get(id).unwrap().undo(), Some(Undo::RemoveDir));
    }

    #[test]
    fn a_failed_operation_is_recorded_but_cannot_be_undone() {
        // It is still history — "we tried and it did not work" is exactly what
        // an audit log is for — but nothing changed, so there is nothing to
        // reverse. True of every kind, including the ones whose undo needs no
        // snapshot: a rename that failed did not happen.
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        j.record(upload("/srv/a", Some("snap-1")).failed("connection reset".to_owned()));
        j.record(
            NewEntry::rename(
                Side::Remote,
                "prod".to_owned(),
                "/srv/a".to_owned(),
                "/srv/b".to_owned(),
            )
            .failed("permission denied".to_owned()),
        );
        j.record(
            NewEntry::new_folder(Side::Remote, "prod".to_owned(), "/srv/c".to_owned())
                .failed("permission denied".to_owned()),
        );

        assert_eq!(j.entries().len(), 3, "they are all in the history");
        assert_eq!(j.last_undoable(), None, "and none of them changed anything");
    }

    #[test]
    fn the_newest_undoable_wins_even_with_later_operations_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        j.record(upload("/srv/old", Some("snap-1")));
        j.record(upload("/srv/new", Some("snap-2")));
        j.record(upload("/srv/fresh", None));

        let undoable = j.last_undoable().expect("two of them replaced files");
        assert_eq!(
            undoable.path, "/srv/new",
            "the most recent one, not the first"
        );
    }

    #[test]
    fn the_side_says_which_machine_changed_and_a_transfer_still_has_a_direction() {
        // `direction` is derived now rather than stored. It has to keep meaning
        // what it meant, because it is the word the history panel shows.
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        j.record(upload("/srv/a", None));
        j.record(download("/home/u/app.js", None));
        let all = j.entries();

        assert_eq!(all[0].side, Side::Remote, "an upload lands on the server");
        assert_eq!(all[0].direction(), Some(Direction::Upload));
        assert_eq!(all[0].path, "/srv/a");

        assert_eq!(all[1].side, Side::Local, "a download lands on this machine");
        assert_eq!(all[1].direction(), Some(Direction::Download));
        assert_eq!(all[1].path, "/home/u/app.js");
    }

    #[test]
    fn the_kinds_that_are_not_transfers_have_no_direction() {
        // "Which way did the bytes go" is not a question a delete answers, and
        // inventing an answer is how a history panel ends up drawing an arrow
        // on a row where nothing moved.
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        let id = j.record(NewEntry::delete(
            Side::Remote,
            "prod".to_owned(),
            "/srv/a".to_owned(),
        ));
        assert_eq!(j.get(id).unwrap().direction(), None);
    }

    #[test]
    fn an_entry_survives_a_round_trip_through_the_file() {
        // The format is a promise to other tools and to `less`. This is the
        // test that notices when a field stops being written.
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(&dir);
        let id = j.record(download("/home/u/app.js", Some("snap-9")));

        let got = Journal::open(dir.path().join("journal.jsonl"))
            .get(id)
            .expect("written and read back");
        assert_eq!(got.kind, Kind::Transfer);
        assert_eq!(got.side, Side::Local);
        assert_eq!(got.host, "prod");
        assert_eq!(got.path, "/home/u/app.js");
        assert_eq!(got.from.as_deref(), Some("/srv/app.js"));
        assert_eq!(got.bytes, 2400);
        assert_eq!(got.replaced.as_deref(), Some("snap-9"));
        assert_eq!(got.outcome, Outcome::Done);
    }

    // ---- the older format ---------------------------------------------------

    #[test]
    fn lines_written_by_the_first_version_are_still_read() {
        // Not politeness. The daemon prunes kept versions the journal no longer
        // mentions, so a line that silently stopped parsing would take the file
        // it was holding on to with it — the same failure the rolled-journal
        // test exists to prevent, arriving by a different route.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"id":1,"at":1756700000,"direction":"upload","host":"prod","#,
                r#""local":"/home/u/app.js","remote":"/srv/app.js","bytes":2400,"#,
                r#""outcome":{"state":"done"},"replaced":"snap-1"}"#,
                "\n",
                r#"{"id":2,"at":1756700100,"direction":"download","host":"prod","#,
                r#""local":"/home/u/index.html","remote":"/srv/index.html","bytes":90,"#,
                r#""outcome":{"state":"done"}}"#,
                "\n",
            ),
        )
        .unwrap();

        let mut j = Journal::open(path);
        let all = j.entries();
        assert_eq!(all.len(), 2, "both old lines read: {all:?}");

        // An upload landed on the server, which is what `side: remote` says.
        assert_eq!(all[0].kind, Kind::Transfer);
        assert_eq!(all[0].side, Side::Remote);
        assert_eq!(all[0].path, "/srv/app.js");
        assert_eq!(all[0].from.as_deref(), Some("/home/u/app.js"));
        assert_eq!(
            all[0].undo(),
            Some(Undo::Restore {
                snapshot: "snap-1".to_owned()
            }),
            "and the version it kept is still restorable"
        );

        assert_eq!(all[1].side, Side::Local);
        assert_eq!(all[1].path, "/home/u/index.html");
        assert_eq!(all[1].from.as_deref(), Some("/srv/index.html"));
        assert!(!all[1].is_undoable(), "it replaced nothing");

        // Ids continue past them rather than colliding.
        assert_eq!(j.record(upload("/srv/next", None)), 3);
    }

    #[test]
    fn a_new_line_is_never_mistaken_for_an_old_one() {
        // The two shapes are told apart by required fields rather than a version
        // number, so this is the test that notices if they ever stop being
        // disjoint — a delete read as a legacy transfer would come back with a
        // direction it never had.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let mut j = Journal::open(path.clone());
        j.record(
            NewEntry::delete(Side::Remote, "prod".to_owned(), "/srv/gone".to_owned())
                .keeping(Some("snap-3".to_owned())),
        );

        let line = std::fs::read_to_string(&path).unwrap();
        assert!(
            !line.contains("direction"),
            "a delete does not write a direction: {line}"
        );
        let back = Journal::open(path).get(1).expect("read back");
        assert_eq!(back.kind, Kind::Delete);
        assert_eq!(back.direction(), None);
    }
}
