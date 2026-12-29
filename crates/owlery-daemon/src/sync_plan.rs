// SPDX-License-Identifier: GPL-3.0-or-later

//! Making one folder look like another, decided before anything happens.
//!
//! Sync/mirror with a dry-run plan. Pure, like every other
//! `*_view` module (invariant 3) — it takes two walks and gives back a list of
//! what it would do, and the dialog renders that. Nothing here transfers,
//! deletes, or touches a filesystem.
//!
//! ## Why the plan is the feature
//!
//! Every sync tool that people trust shows the plan first, and every one people
//! do not, does not. The reason people
//! stay with clients they dislike is that those clients never eat their work,
//! and a sync is the single operation in a file-transfer client with the most
//! ways to do exactly that. So the output of this module is a *list a person
//! reads*, with every row carrying the reason it is there, and the rows that
//! could lose something arriving **unticked**.
//!
//! That last part is the whole design, and it is the difference between
//! WinSCP's checklist and a progress bar. Three kinds of row are listed and not
//! ticked:
//!
//! * the destination's copy is **newer** than the source's — copying would put
//!   older work over newer work, which is the one outcome nobody ever wants by
//!   accident;
//! * the two are the same size and **nothing said when either changed**, so
//!   they may well be identical (`compare::Verdict::Unknown` exists for exactly
//!   this) — ticking them all by default would re-send an entire tree on every
//!   sync to a server that does not report modification times;
//! * a mirror's deletions, when the [`Guard`] has tripped.
//!
//! A row that is listed and unticked is honest in both directions: nothing
//! happens to it, and the user can see that it did not and why.
//!
//! ## What a truncated walk would do, and why it cannot
//!
//! The one input that would make a mirror catastrophic is a *partial* source
//! walk: everything the truncation hid looks like a file the source has not got,
//! and a mirror deletes it. [`Guard`] cannot catch that — a plan that deletes a
//! tenth of the destination is an ordinary plan.
//!
//! It cannot happen, and it is worth writing down why rather than relying on
//! noticing: both `Browsable::walk` implementations turn a walk that hits
//! `MAX_WALK_ENTRIES` into an `Err`, not a short list, and `browser::sync_folders`
//! reports that and stops before this module is ever called. The safety of the
//! mirror therefore rests on a property of the walk, so anything that made a cap
//! return partial results would break a feature two files away.
//!
//! ## The one hole left, said out loud
//!
//! A local directory reached twice — once by its real name and once through a
//! symlink — is walked only the first time, and the second name comes back as
//! an empty folder. A mirror then reads the destination's copies of its
//! contents as surplus. It is not caught by [`blocked_by_ancestor`], because
//! the symlink *is* a directory in the source walk; catching it would mean the
//! walk reporting per-directory whether it actually enumerated, which is a
//! change to a trait two features depend on. Recorded rather than fixed, and
//! the plan still shows every deletion before it happens, which is the backstop
//! this whole module is built on.
//!
//! ## What is never offered at all
//!
//! One case is a refusal rather than an unticked row. Where one side has a
//! *file* and the other has a *directory* of the same name, there is no
//! sensible act: replacing the directory means deleting a tree the user never
//! looked at, and replacing the file means the same in reverse. It appears in
//! [`Plan::held`] with its reason and no row that could be ticked — the same
//! shape as the host-key screen having no accept action for a revoked key.

use std::collections::BTreeMap;

/// An entry in a complete tree walk, relative to its root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub rel: String,
    pub is_dir: bool,
    pub len: u64,
    pub modified: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Facts {
    pub len: u64,
    pub modified: Option<i64>,
}

impl Found {
    #[must_use]
    pub fn file(rel: &str) -> Self {
        Self {
            rel: rel.to_owned(),
            is_dir: false,
            len: 0,
            modified: None,
        }
    }
    #[must_use]
    pub fn dir(rel: &str) -> Self {
        Self {
            is_dir: true,
            ..Self::file(rel)
        }
    }
    #[must_use]
    pub fn sized(mut self, len: u64) -> Self {
        self.len = len;
        self
    }
    #[must_use]
    pub fn changed(mut self, modified: Option<i64>) -> Self {
        self.modified = modified;
        self
    }
    #[must_use]
    pub const fn facts(&self) -> Facts {
        Facts {
            len: self.len,
            modified: self.modified,
        }
    }
}

/// Which way the copying goes.
///
/// Named for the destination rather than the verb, because every sentence this
/// module produces is about what happens *to* somewhere: "delete 4 files on the
/// server" is a thing a person weighs, and "upload with deletes" is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// The remote folder is made to look like the local one.
    ToRemote,
    /// The local folder is made to look like the remote one.
    ToLocal,
}

impl Way {
    /// The destination, in the words the dialog uses.
    #[must_use]
    pub const fn destination(self) -> &'static str {
        match self {
            Way::ToRemote => "the server",
            Way::ToLocal => "this machine",
        }
    }

    /// The source.
    #[must_use]
    pub const fn source(self) -> &'static str {
        match self {
            Way::ToRemote => "this machine",
            Way::ToLocal => "the server",
        }
    }
}

/// What happens to what is only on the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Leave it. The destination ends up with everything the source has, plus
    /// whatever it already had.
    ///
    /// The default, and it is the default because it is the only one of the two
    /// that cannot lose anything: every act it produces either creates a file
    /// or replaces one whose previous version the daemon keeps.
    #[default]
    Additive,
    /// Delete it, so the destination becomes a copy of the source.
    Mirror,
}

/// What one row of the plan would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// Nothing of this name on the destination.
    Copy,
    /// Something of this name is there, and would be replaced. The previous
    /// version is kept by the daemon like any other overwrite (invariant 7).
    Replace,
    /// Only on the destination, and the mode says to remove it.
    Delete,
}

/// Why a row is in the plan. Shown beside it — a checklist whose rows do not
/// say why they are there is a progress bar with extra steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Not on the destination at all.
    Missing,
    /// The source's copy is more recently modified.
    SourceNewer,
    /// They differ in size. Nothing says which is newer, but they are certainly
    /// not the same file.
    Sizes,
    /// The same size, and at least one side reported no modification time — so
    /// they may be identical and may not. **Never ticked by default.**
    CannotTell,
    /// The destination's copy is more recently modified. **Never ticked by
    /// default**: copying would put older work over newer work.
    DestinationNewer,
    /// Only on the destination, and the mode is [`Mode::Mirror`].
    Extra,
}

impl Why {
    /// The words beside the row.
    #[must_use]
    pub const fn wording(self) -> &'static str {
        match self {
            Why::Missing => "not on the other side",
            Why::SourceNewer => "newer here",
            Why::Sizes => "a different size",
            Why::CannotTell => "same size, and neither side gave a date — it may already match",
            Why::DestinationNewer => "the copy over there is newer",
            Why::Extra => "only on the other side",
        }
    }

    /// Whether a row with this reason starts ticked.
    ///
    /// The two that do not are the two that can lose something a person would
    /// mind losing. They are still *listed*, because a sync that quietly did
    /// less than it said is the other way to lose someone's trust.
    #[must_use]
    pub const fn starts_ticked(self) -> bool {
        !matches!(self, Why::DestinationNewer | Why::CannotTell)
    }
}

/// One row of the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// Relative to both roots, so the same string names it on either side.
    pub rel: String,
    pub is_dir: bool,
    pub act: Act,
    pub why: Why,
    /// What moving it would cost, in bytes. Zero for a directory and for a file
    /// whose side reported no size.
    pub bytes: u64,
    pub ticked: bool,
}

/// Something the plan will not do, and why. No row, nothing to tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub rel: String,
    pub why: Reason,
}

/// Why something is not in the plan at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// A file on one side, a directory on the other. Acting either way means
    /// removing a tree nobody looked at.
    KindClash,
    /// The same size and the same second, on both sides.
    AlreadyMatches,
    /// An exclude pattern matched it, or matched a folder it is in.
    Excluded(String),
    /// The source walk never looked inside the named folder, so it cannot be
    /// used as evidence that this is not on the source.
    NotLookedIn(String),
    /// A folder that would have been removed, holding something that is
    /// staying.
    HoldsSomethingKept,
    /// The other side has a name that differs from this one only by case. On
    /// a server that ignores case they are one file, so copying one replaces
    /// the other and deleting the other deletes both.
    CaseOnly(String),
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reason::KindClash => f.write_str(
                "one side has a file and the other has a folder of that name — Owlery will \
                 not choose between them",
            ),
            Reason::AlreadyMatches => f.write_str("already the same size and date"),
            Reason::Excluded(pattern) => write!(f, "excluded by {pattern}"),
            Reason::NotLookedIn(dir) => write!(
                f,
                "Owlery never looked inside {dir} on the other side — it is not a folder \
                 there, or could not be read — so it cannot tell whether this is missing \
                 or merely unseen, and will not delete it"
            ),
            Reason::HoldsSomethingKept => {
                f.write_str("it still holds something that is not being removed")
            }
            Reason::CaseOnly(other) => write!(
                f,
                "the other side has {other}, which differs only in capital letters — on a \
                 server that ignores case they are the same file, so Owlery will not choose"
            ),
        }
    }
}

/// A reason a mirror's deletions arrive unticked.
///
/// The guard exists because of one specific accident, and it is the accident
/// that has eaten more data than any other in this class of tool: the source
/// listing comes back empty — a wrong path, a folder not mounted yet, a server
/// that answered a listing with nothing — and a mirror faithfully deletes the
/// destination to match. Everything about that is working as designed, which is
/// why nothing about it can be caught by the code that does the deleting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Guard {
    /// The source has nothing in it and the destination has something. Almost
    /// never what somebody means, and catastrophic when it is not.
    SourceEmpty { losing: usize },
    /// The deletions are most of the destination.
    MostOfIt { losing: usize, of: usize },
}

impl std::fmt::Display for Guard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Guard::SourceEmpty { losing } => write!(
                f,
                "The folder being copied from is empty, and mirroring would delete all {losing} \
                 items on the other side. That is almost always a wrong path rather than an \
                 intention, so nothing is ticked. Tick them yourself if you meant it."
            ),
            Guard::MostOfIt { losing, of } => write!(
                f,
                "Mirroring would delete {losing} of the {of} items on the other side. That is \
                 most of it, so nothing to be deleted is ticked — check the folders are the \
                 pair you meant before ticking them."
            ),
        }
    }
}

/// Deletions above this share of the destination trip [`Guard::MostOfIt`].
///
/// A share rather than a count. A count has to be either small enough to fire
/// on ordinary large mirrors — where it is noise, and noise gets clicked
/// through — or large enough to miss a small folder being wiped. A share is the
/// same strictness at every size.
const GUARD_SHARE: f64 = 0.5;

/// …but not below this many deletions.
///
/// Without a floor the share fires constantly on small folders — two of three
/// is two thirds — and a guard that fires on the ordinary case is one people
/// learn to click through, which is worse than not having it. Below this many,
/// **the list is the warning**: a person can read three rows and see what they
/// say. Above it they cannot, and that is exactly where a guard earns its
/// place.
const GUARD_FLOOR: usize = 3;

/// Everything a sync would do, decided before any of it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub way: Way,
    pub mode: Mode,
    pub steps: Vec<Step>,
    /// What will not be done, and why.
    pub held: Vec<Held>,
    /// Set when the mirror guard tripped; the deletions are then unticked.
    pub guard: Option<Guard>,
}

impl Plan {
    /// The rows that will actually happen.
    #[must_use]
    pub fn ticked(&self) -> Vec<&Step> {
        self.steps.iter().filter(|s| s.ticked).collect()
    }

    /// Whether running it would do anything at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steps.iter().all(|s| !s.ticked)
    }

    /// How many bytes the ticked copies move.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.ticked()
            .iter()
            .filter(|s| s.act != Act::Delete)
            .map(|s| s.bytes)
            .sum()
    }

    /// The one line above the list.
    ///
    /// Counts the three acts separately, because they are three different
    /// things to agree to and a single total hides the only one that can lose
    /// anything. A plan that deletes says so first, for the same reason the
    /// import summary says how many passwords it found before it says anything
    /// else.
    #[must_use]
    pub fn summary(&self) -> String {
        let ticked = self.ticked();
        if ticked.is_empty() {
            return format!(
                "Nothing to do — {} already matches {}.",
                self.way.destination(),
                self.way.source()
            );
        }
        let count = |act: Act| ticked.iter().filter(|s| s.act == act).count();
        let (new, replaced, deleted) = (count(Act::Copy), count(Act::Replace), count(Act::Delete));
        let mut parts = Vec::new();
        if deleted > 0 {
            parts.push(format!("delete {deleted}"));
        }
        if replaced > 0 {
            parts.push(format!("replace {replaced}"));
        }
        if new > 0 {
            parts.push(format!("copy {new} new"));
        }
        let items = |n: usize| if n == 1 { "item" } else { "items" };
        format!(
            "On {}: {} {}.",
            self.way.destination(),
            parts.join(", "),
            items(new + replaced + deleted)
        )
    }
}

/// The folders that have to exist on the destination before `steps` can run.
///
/// Derived from the *files*, not from the folder rows. A folder row is in the
/// plan only because something goes in it, so unticking one while leaving its
/// contents ticked is not a decision — it is a way to make every file under it
/// fail with "no such file or directory", which reads as the sync being broken
/// rather than as obedience. Taking the parents of what is actually being
/// copied means the ticks that matter are the ones on files, and a folder row
/// left ticked with nothing under it is still made, because somebody ticking an
/// empty folder means it.
///
/// Returned relative, like everything else here; the caller joins them onto the
/// destination root. Shallowest first, which is the order they can be made in —
/// though `Transport::create_dir` makes parents anyway, so this is the belt to
/// that braces.
#[must_use]
pub fn folders_needed(steps: &[Step]) -> Vec<String> {
    let mut wanted: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for step in steps.iter().filter(|s| s.act != Act::Delete) {
        if step.is_dir {
            wanted.insert(step.rel.clone());
            continue;
        }
        if let Some((parent, _)) = step.rel.rsplit_once('/') {
            if !parent.is_empty() {
                wanted.insert(parent.to_owned());
            }
        }
    }
    let mut out: Vec<String> = wanted.into_iter().collect();
    out.sort_by_key(|rel| (depth(rel), rel.clone()));
    out
}

/// What the status line says once a sync is on the queue.
///
/// Counts the two acts separately for the same reason [`Plan::summary`] does:
/// they are two different things to have agreed to, and the one that can lose
/// something is the one a person wants to see confirmed back to them.
#[must_use]
pub fn queued_line(copied: usize, deleted: usize, destination: &str) -> String {
    let items = |n: usize| if n == 1 { "item" } else { "items" };
    match (copied, deleted) {
        (0, 0) => "Nothing was queued.".to_owned(),
        (c, 0) => format!("Queued {c} {} → {destination}", items(c)),
        (0, d) => format!("Queued {d} {} to be deleted in {destination}", items(d)),
        (c, d) => format!(
            "Queued {c} {} → {destination}, and {d} to be deleted there",
            items(c)
        ),
    }
}

/// Does `rel` match `pattern`?
///
/// Deliberately small: `*` matches within one path segment, `**` matches across
/// them, and a pattern with no slash in it is matched against **every segment**
/// so `*.log` and `node_modules` both do what anybody typing them means. That
/// last rule is the one that makes the field usable without a manual, and it is
/// how `.gitignore` behaves, which is the syntax people already have in their
/// fingers.
///
/// Not a full glob: no character classes, no `?`, no negation. Each of those is
/// a way to write a pattern that excludes more than the writer expected, and the
/// plan is reviewed before it runs but the *exclusions* are the part of a plan
/// nobody reads. A pattern that is too simple to be surprising is the right kind
/// of simple here.
#[must_use]
pub fn excluded(rel: &str, pattern: &str) -> bool {
    // A leading slash anchors, which matching from the root already does. A
    // trailing one is how a .gitignore names a folder, and the dialog invites
    // .gitignore lines: left on, `uploads/` matched nothing and a mirror
    // deleted what the screen said was protected (2026-12-09). Excluding a
    // folder excludes what is in it, so without the slash it means the same.
    let pattern = pattern.trim().trim_matches('/');
    if pattern.is_empty() {
        return false;
    }
    if !pattern.contains('/') {
        return rel.split('/').any(|segment| glob(segment, pattern));
    }
    // **A pattern names a thing, and excluding a thing excludes what is inside
    // it.** Matching the whole `rel` and nothing else is the reading that turns
    // an exclusion into a trap: `build/*` would hold `build/x` and then let a
    // mirror delete `build/x/y`, and `/logs` would hold the folder while every
    // file in it went — with the dialog saying, truthfully as far as it knew,
    // that anything left out is protected over there.
    //
    // So every prefix of the path is tried. A slashless pattern already
    // behaves this way for free, because it is matched against each segment;
    // this is the same rule written out for the case where it is not free.
    let mut walked = String::new();
    for segment in rel.split('/') {
        if !walked.is_empty() {
            walked.push('/');
        }
        walked.push_str(segment);
        if glob(&walked, pattern) {
            return true;
        }
    }
    false
}

/// `*` matches any run of characters other than `/`; `**` matches anything.
///
/// A table over (place in the text, place in the pattern) rather than trying
/// every split point recursively. The recursive form was exponential in the
/// number of stars: ten `**e` took two seconds against one path, and the
/// patterns are not only hand-typed — an agent can send them (2026-12-09).
fn glob(text: &str, pattern: &str) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum Token {
        Char(char),
        Star,
        Stars,
    }
    let mut tokens = Vec::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        tokens.push(match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                Token::Stars
            }
            '*' => Token::Star,
            c => Token::Char(c),
        });
    }
    let text: Vec<char> = text.chars().collect();
    // `next[j]` is whether `text[i+1..]` matches `tokens[j..]`; `here[j]` the
    // same for `text[i..]`. Filled from the end of the text backwards.
    let mut next = vec![false; tokens.len() + 1];
    next[tokens.len()] = true;
    for j in (0..tokens.len()).rev() {
        next[j] = matches!(tokens[j], Token::Star | Token::Stars) && next[j + 1];
    }
    for &c in text.iter().rev() {
        let mut here = vec![false; tokens.len() + 1];
        for j in (0..tokens.len()).rev() {
            here[j] = match tokens[j] {
                Token::Char(p) => p == c && next[j + 1],
                Token::Star => here[j + 1] || (c != '/' && next[j]),
                Token::Stars => here[j + 1] || next[j],
            };
        }
        next = here;
    }
    next[0]
}

/// Decide what a sync would do.
///
/// `source` and `destination` are walks of the two roots, each naming its
/// entries relative to its own root — which is what makes one `rel` name the
/// same thing on both sides, and is why `Browsable::walk` reports relative paths
/// in the first place.
///
/// Pure, and pure in the way that matters: it never asks a filesystem anything,
/// so every case below — a server that gives no dates, a destination newer than
/// its source, a mirror pointed at an empty folder — is a unit test rather than
/// something you have to arrange two machines to see.
#[must_use]
pub fn plan(
    way: Way,
    mode: Mode,
    source: &[Found],
    destination: &[Found],
    exclude: &[String],
) -> Plan {
    let there: BTreeMap<&str, &Found> = destination.iter().map(|f| (f.rel.as_str(), f)).collect();
    let here: BTreeMap<&str, &Found> = source.iter().map(|f| (f.rel.as_str(), f)).collect();

    let mut steps = Vec::new();
    let mut held = Vec::new();

    // Names with a twin on the other side that differs only by case. Found
    // before anything is planned, because the dangerous half is the mirror's
    // deletion and the copy that precedes it has to be held for the same reason.
    fn folded(side: &[Found]) -> BTreeMap<String, &str> {
        side.iter()
            .map(|f| (f.rel.to_lowercase(), f.rel.as_str()))
            .collect()
    }
    let (there_folded, here_folded) = (folded(destination), folded(source));
    let twin = |rel: &str, exact: &BTreeMap<&str, &Found>, other: &BTreeMap<String, &str>| {
        if exact.contains_key(rel) {
            return None;
        }
        other
            .get(&rel.to_lowercase())
            .map(|t| Reason::CaseOnly((*t).to_owned()))
    };

    let excluded_by = |rel: &str| {
        exclude
            .iter()
            .find(|p| excluded(rel, p))
            .map(|p| Reason::Excluded(p.clone()))
    };

    // The names whose *contents* must not be touched on either side, because
    // the two sides disagree about what they are. Collected in the first pass
    // and applied to both — a clash at `docs` is a reason to leave `docs/a.txt`
    // alone whichever side it is on.
    let mut clashing: Vec<&str> = Vec::new();

    for found in source {
        if let Some(why) = excluded_by(&found.rel) {
            held.push(Held {
                rel: found.rel.clone(),
                why,
            });
            continue;
        }
        if under_any(&found.rel, &clashing) {
            continue;
        }
        if let Some(why) = twin(&found.rel, &there, &there_folded) {
            held.push(Held {
                rel: found.rel.clone(),
                why,
            });
            continue;
        }
        match there.get(found.rel.as_str()) {
            None => steps.push(step(found, Act::Copy, Why::Missing)),
            Some(other) => {
                if found.is_dir != other.is_dir {
                    held.push(Held {
                        rel: found.rel.clone(),
                        why: Reason::KindClash,
                    });
                    clashing.push(&found.rel);
                    continue;
                }
                // Both directories: nothing to copy. What is *inside* is the
                // rest of this loop, because the walk is flat and every file
                // under it is its own entry.
                if found.is_dir {
                    continue;
                }
                match verdict(found, other) {
                    None => held.push(Held {
                        rel: found.rel.clone(),
                        why: Reason::AlreadyMatches,
                    }),
                    Some(why) => steps.push(step(found, Act::Replace, why)),
                }
            }
        }
    }

    if mode == Mode::Mirror {
        let mut spared: Vec<String> = Vec::new();
        for found in destination {
            if here.contains_key(found.rel.as_str()) {
                continue;
            }
            if let Some(why) = excluded_by(&found.rel) {
                // An excluded file on the destination is *protected*, not
                // ignored: the whole point of excluding `.env` is that a mirror
                // must not delete the one over there.
                held.push(Held {
                    rel: found.rel.clone(),
                    why,
                });
                spared.push(found.rel.clone());
                continue;
            }
            // **The one rule that decides whether this feature can eat somebody's
            // work.** "Not in the source walk" and "not on the source" are not
            // the same statement, and a mirror that treats them as one deletes
            // whatever the walk did not manage to look inside.
            //
            // Two ways a subtree is missing from a walk that *succeeded*: the
            // source has a file where the destination has a folder of that name
            // — the clash this module refuses to act on at all, and then
            // quietly emptied — and a source directory that could not be listed,
            // which both arms report as a leaf rather than failing the whole
            // walk. See `blocked_by_ancestor`, which is careful to block on
            // those and not on plain absence, because plain absence is exactly
            // the case a mirror exists for.
            if let Some(why) = twin(&found.rel, &here, &here_folded) {
                held.push(Held {
                    rel: found.rel.clone(),
                    why,
                });
                spared.push(found.rel.clone());
                continue;
            }
            if let Some(missing) = blocked_by_ancestor(&found.rel, &here) {
                held.push(Held {
                    rel: found.rel.clone(),
                    why: Reason::NotLookedIn(missing),
                });
                spared.push(found.rel.clone());
                continue;
            }
            steps.push(step(found, Act::Delete, Why::Extra));
        }
        // A folder cannot go while something inside it is staying. Dropped here
        // rather than left to fail on the server: `SSH_FXP_RMDIR` would refuse
        // it, which is the right refusal in the wrong place — a plan that lists
        // a step it can already know cannot succeed is a plan the user cannot
        // read.
        // To a fixpoint, not once: sparing `a/b` spares `a`, which spares its
        // parent in turn. One pass would leave the grandparent proposing a
        // removal that cannot happen.
        while let Some(rel) = steps
            .iter()
            .find(|s| {
                s.act == Act::Delete && s.is_dir && spared.iter().any(|k| is_under(k, &s.rel))
            })
            .map(|s| s.rel.clone())
        {
            steps.retain(|s| !(s.act == Act::Delete && s.rel == rel));
            held.push(Held {
                rel: rel.clone(),
                why: Reason::HoldsSomethingKept,
            });
            spared.push(rel);
        }
    }

    // Deepest first among the deletions, so a directory goes after what is in
    // it. The same order `files_view::delete_plan` produces and for the same
    // reason: `SSH_FXP_RMDIR` refuses a directory with anything in it, which is
    // a safety net rather than an obstacle (invariant 8).
    steps.sort_by(|a, b| match (a.act, b.act) {
        (Act::Delete, Act::Delete) => depth(&b.rel).cmp(&depth(&a.rel)).then(b.rel.cmp(&a.rel)),
        // Copies before deletes, and shallowest first among them, so a folder
        // exists before anything lands in it.
        (Act::Delete, _) => std::cmp::Ordering::Greater,
        (_, Act::Delete) => std::cmp::Ordering::Less,
        _ => depth(&a.rel).cmp(&depth(&b.rel)).then(a.rel.cmp(&b.rel)),
    });

    let guard = guard(&steps, source.len(), destination.len());
    if guard.is_some() {
        for step in &mut steps {
            if step.act == Act::Delete {
                step.ticked = false;
            }
        }
    }

    Plan {
        way,
        mode,
        steps,
        held,
        guard,
    }
}

/// Whether the mirror's deletions are the shape of an accident.
///
/// `source_size` and `destination_size` are the two walks' lengths, asked of
/// the walks and not inferred from the steps: "the source is empty" and "every
/// step is a deletion" look identical in a plan and are not the same thing at
/// all — the second is also what a source that matches the destination exactly
/// produces, which is a sync that is working.
fn guard(steps: &[Step], source_size: usize, destination_size: usize) -> Option<Guard> {
    let losing = steps.iter().filter(|s| s.act == Act::Delete).count();
    if losing == 0 {
        return None;
    }
    // Nothing at all on the source side, and things on the destination. The
    // classic wrong-path mirror, and it trips at any size because the *shape*
    // is the evidence rather than the count.
    if source_size == 0 {
        return Some(Guard::SourceEmpty { losing });
    }
    #[allow(clippy::cast_precision_loss)]
    if losing >= GUARD_FLOOR
        && destination_size > 0
        && losing as f64 / destination_size as f64 > GUARD_SHARE
    {
        return Some(Guard::MostOfIt {
            losing,
            of: destination_size,
        });
    }
    None
}

fn step(found: &Found, act: Act, why: Why) -> Step {
    Step {
        rel: found.rel.clone(),
        is_dir: found.is_dir,
        act,
        why,
        bytes: if found.is_dir { 0 } else { found.len },
        ticked: why.starts_ticked(),
    }
}

/// Is `rel` inside `dir`, or `dir` itself?
///
/// String-prefixed with the separator appended, so `buildings` is not inside
/// `build` — the bug every path-prefix check makes once.
fn is_under(rel: &str, dir: &str) -> bool {
    rel == dir || rel.starts_with(&format!("{dir}/"))
}

/// Is `rel` inside any of `dirs`?
fn under_any(rel: &str, dirs: &[&str]) -> bool {
    dirs.iter().any(|d| is_under(rel, d) && rel != *d)
}

/// The nearest ancestor of `rel` that the source has, but not as a folder.
///
/// **Absence is not the test, and that distinction is the whole function.** An
/// ancestor missing from the source walk entirely means the source really has
/// nothing there — the folder itself is being deleted and its contents with it,
/// which is what a mirror is for. An ancestor that is *present and is not a
/// folder* means something else: the walk looked and found something it could
/// not go inside. Both arms report an unlistable directory that way — as a leaf
/// rather than failing the whole walk — and a genuine file-against-folder clash
/// looks identical. In neither case are we entitled to say what is inside it on
/// the source, so in neither case may we delete what is inside it on the
/// destination.
fn blocked_by_ancestor(rel: &str, source: &BTreeMap<&str, &Found>) -> Option<String> {
    let mut walked = String::new();
    let mut segments = rel.split('/').peekable();
    while let Some(segment) = segments.next() {
        // The last segment is the entry itself, not an ancestor.
        segments.peek()?;
        if !walked.is_empty() {
            walked.push('/');
        }
        walked.push_str(segment);
        if source.get(walked.as_str()).is_some_and(|f| !f.is_dir) {
            return Some(walked);
        }
    }
    None
}

/// How many segments deep a relative path is.
fn depth(rel: &str) -> usize {
    rel.split('/').filter(|s| !s.is_empty()).count()
}

/// Why these two differ, or `None` when nothing says they do.
///
/// The same quick check `compare::Verdict` makes, and with the same caveat
/// written in the same place: same size and same second is *probably* the same
/// bytes, and proving it means reading both files end to end — which for the
/// remote side is downloading everything the sync exists to avoid downloading.
/// Where it differs is what it does with "we were not told": `compare` has a
/// verdict for it and this has a *step*, unticked, because the user is the one
/// who knows whether their server reports dates.
fn verdict(source: &Found, destination: &Found) -> Option<Why> {
    // **The dates are asked first, and that ordering is the safety property.**
    // Asking the sizes first looks natural — a size difference is proof they
    // differ, where a date is only evidence — and it gets the one case that
    // matters exactly backwards: a destination that is both newer *and* a
    // different size is somebody else's more recent work, and answering "the
    // sizes differ" makes it a ticked row that overwrites them. The size is the
    // right answer to "do these differ" and the wrong answer to "which way
    // should this go", and only the second question is being asked here.
    match (source.modified, destination.modified) {
        (Some(a), Some(b)) if a > b => Some(Why::SourceNewer),
        (Some(a), Some(b)) if a < b => Some(Why::DestinationNewer),
        // The same second. The size is then the only thing left that can say
        // they differ, and it is conclusive when it does.
        (Some(_), Some(_)) => (source.len != destination.len).then_some(Why::Sizes),
        // At least one side said nothing about when. A size difference still
        // proves they differ; matching sizes prove nothing either way.
        _ => Some(if source.len == destination.len {
            Why::CannotTell
        } else {
            Why::Sizes
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(rel: &str, len: u64, modified: Option<i64>) -> Found {
        Found {
            rel: rel.to_owned(),
            is_dir: false,
            len,
            modified,
        }
    }
    fn dir(rel: &str) -> Found {
        Found {
            rel: rel.to_owned(),
            is_dir: true,
            len: 0,
            modified: None,
        }
    }
    fn find<'a>(plan: &'a Plan, rel: &str) -> Option<&'a Step> {
        plan.steps.iter().find(|s| s.rel == rel)
    }
    fn held_for<'a>(plan: &'a Plan, rel: &str) -> Option<&'a Held> {
        plan.held.iter().find(|h| h.rel == rel)
    }

    #[test]
    fn a_file_the_other_side_has_not_got_is_copied() {
        let plan = plan(
            Way::ToRemote,
            Mode::Additive,
            &[file("a.txt", 10, Some(100))],
            &[],
            &[],
        );
        let step = find(&plan, "a.txt").expect("a step");
        assert_eq!((step.act, step.why), (Act::Copy, Why::Missing));
        assert!(step.ticked);
        assert_eq!(plan.bytes(), 10);
    }

    #[test]
    fn a_file_that_already_matches_is_not_a_row_at_all() {
        // Not an unticked row: an unticked row is a decision the user could
        // make differently, and there is nothing to decide about a file that is
        // the same size and the same second on both sides.
        let plan = plan(
            Way::ToRemote,
            Mode::Additive,
            &[file("a.txt", 10, Some(100))],
            &[file("a.txt", 10, Some(100))],
            &[],
        );
        assert!(plan.steps.is_empty());
        assert_eq!(
            held_for(&plan, "a.txt").map(|h| &h.why),
            Some(&Reason::AlreadyMatches)
        );
        assert!(plan.is_empty());
        assert!(plan.summary().starts_with("Nothing to do"));
    }

    #[test]
    fn a_newer_copy_on_the_destination_is_listed_and_not_ticked() {
        // The one outcome nobody ever wants by accident: older work over newer
        // work. Listed, so a sync that did less than it said is still visible.
        let plan = plan(
            Way::ToRemote,
            Mode::Additive,
            &[file("a.txt", 10, Some(100))],
            &[file("a.txt", 10, Some(500))],
            &[],
        );
        let step = find(&plan, "a.txt").expect("a step");
        assert_eq!(step.why, Why::DestinationNewer);
        assert!(!step.ticked);
        assert!(
            plan.is_empty(),
            "and nothing would happen if it were run as-is"
        );
    }

    #[test]
    fn a_newer_destination_stays_unticked_even_when_the_sizes_differ() {
        // The case that made this ask the dates first. A size difference is
        // *proof* they differ where a date is only evidence, so answering with
        // the size looks like the rigorous choice — and it turns somebody
        // else's more recent work into a ticked row that overwrites them. The
        // size answers "do these differ"; only the date answers "which way
        // should this go", and that is the question being asked.
        let plan = plan(
            Way::ToRemote,
            Mode::Additive,
            &[file("a.txt", 10, Some(100))],
            &[file("a.txt", 999, Some(500))],
            &[],
        );
        let step = find(&plan, "a.txt").expect("a step");
        assert_eq!(step.why, Why::DestinationNewer);
        assert!(
            !step.ticked,
            "a bigger, newer file over there is not ours to replace"
        );
    }

    #[test]
    fn a_size_difference_settles_it_when_the_dates_cannot() {
        // Same second: the size is then the only thing left that can say they
        // differ, and it is conclusive when it does.
        let same_second = plan(
            Way::ToRemote,
            Mode::Additive,
            &[file("a.txt", 10, Some(100))],
            &[file("a.txt", 11, Some(100))],
            &[],
        );
        let step = find(&same_second, "a.txt").expect("a step");
        assert_eq!(step.why, Why::Sizes);
        assert!(step.ticked);

        // No date at all on one side, and different sizes: still conclusive,
        // and not `CannotTell` — we can tell.
        let no_date = plan(
            Way::ToRemote,
            Mode::Additive,
            &[file("a.txt", 10, Some(100))],
            &[file("a.txt", 11, None)],
            &[],
        );
        assert_eq!(find(&no_date, "a.txt").expect("a step").why, Why::Sizes);
    }

    #[test]
    fn same_size_and_no_date_is_a_row_the_user_has_to_tick() {
        // Ticking these by default re-sends an entire tree on every sync to a
        // server that does not report modification times, which is a lot of
        // servers. Hiding them would be a sync that silently did less than it
        // said. So: listed, unticked, with the reason.
        let plan = plan(
            Way::ToRemote,
            Mode::Additive,
            &[file("a.txt", 10, Some(100))],
            &[file("a.txt", 10, None)],
            &[],
        );
        let step = find(&plan, "a.txt").expect("a step");
        assert_eq!(step.why, Why::CannotTell);
        assert!(!step.ticked);
        assert!(Why::CannotTell.wording().contains("may already match"));
    }

    #[test]
    fn a_file_against_a_folder_is_refused_rather_than_offered() {
        // Acting either way means removing a tree nobody looked at, so there is
        // no row to tick — the same shape as a revoked host key having no
        // accept action at all.
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[file("thing", 10, Some(100))],
            &[dir("thing")],
            &[],
        );
        assert!(plan.steps.is_empty());
        assert_eq!(
            held_for(&plan, "thing").map(|h| &h.why),
            Some(&Reason::KindClash)
        );
    }

    #[test]
    fn additive_leaves_what_is_only_on_the_destination() {
        let plan = plan(
            Way::ToRemote,
            Mode::Additive,
            &[file("a.txt", 1, Some(1))],
            &[file("b.txt", 1, Some(1))],
            &[],
        );
        assert!(find(&plan, "b.txt").is_none());
        assert!(plan.steps.iter().all(|s| s.act != Act::Delete));
    }

    #[test]
    fn mirror_deletes_what_is_only_on_the_destination() {
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[file("a.txt", 1, Some(1)), file("b.txt", 1, Some(1))],
            &[
                file("b.txt", 1, Some(1)),
                file("gone.txt", 1, Some(1)),
                file("also.txt", 1, Some(1)),
            ],
            &[],
        );
        let gone = find(&plan, "gone.txt").expect("a deletion");
        assert_eq!((gone.act, gone.why), (Act::Delete, Why::Extra));
        // Two of three is two thirds, and the guard still does not trip: below
        // the floor, the list *is* the warning — a person can read two rows.
        assert_eq!(
            plan.guard, None,
            "a guard that fires on the ordinary case gets clicked through"
        );
        assert!(gone.ticked, "the mode is the whole meaning of Mirror");
    }

    #[test]
    fn a_mirror_from_an_empty_folder_ticks_nothing() {
        // The accident that has eaten more data than any other in this class of
        // tool: a wrong path, a folder not mounted yet, a listing that came back
        // empty — and a mirror faithfully deletes the destination to match.
        // Everything about it is working as designed, which is exactly why the
        // code doing the deleting can never catch it.
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[],
            &[file("a", 1, Some(1)), file("b", 1, Some(1))],
            &[],
        );
        assert_eq!(plan.guard, Some(Guard::SourceEmpty { losing: 2 }));
        assert!(plan.steps.iter().all(|s| !s.ticked));
        assert!(plan.is_empty(), "and running it as it stands does nothing");
        assert!(
            plan.guard
                .as_ref()
                .unwrap()
                .to_string()
                .contains("wrong path"),
            "the sentence has to say what it thinks happened, not just refuse"
        );
    }

    #[test]
    fn a_mirror_that_would_delete_most_of_the_destination_ticks_nothing() {
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[file("keep", 1, Some(1))],
            &[
                file("keep", 1, Some(1)),
                file("a", 1, Some(1)),
                file("b", 1, Some(1)),
                file("c", 1, Some(1)),
            ],
            &[],
        );
        assert_eq!(plan.guard, Some(Guard::MostOfIt { losing: 3, of: 4 }));
        assert!(plan
            .steps
            .iter()
            .filter(|s| s.act == Act::Delete)
            .all(|s| !s.ticked));
        assert!(
            plan.guard
                .as_ref()
                .unwrap()
                .to_string()
                .contains("the pair you meant"),
            "and it names what to go and check, rather than only refusing"
        );
    }

    #[test]
    fn a_source_that_matches_its_destination_is_not_an_empty_source() {
        // Both look identical in a plan — every step is a deletion — and only
        // one of them is an accident. Asking the walks their length rather than
        // reading it off the steps is what tells them apart.
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[file("keep", 1, Some(1)), file("also", 1, Some(1))],
            &[
                file("keep", 1, Some(1)),
                file("also", 1, Some(1)),
                file("gone", 1, Some(1)),
            ],
            &[],
        );
        assert!(plan.steps.iter().all(|s| s.act == Act::Delete));
        assert_eq!(plan.guard, None, "a working sync is not a wrong path");
        assert!(find(&plan, "gone").expect("a deletion").ticked);
    }

    #[test]
    fn deletions_are_deepest_first_and_copies_come_before_them() {
        // A directory goes after what is in it, or `SSH_FXP_RMDIR` refuses —
        // which is the safety net, not an obstacle (invariant 8). And a folder
        // exists before anything lands in it.
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[dir("new"), file("new/deep.txt", 1, Some(1))],
            &[
                dir("old"),
                dir("old/inner"),
                file("old/inner/leaf.txt", 1, Some(1)),
                file("old/thing.txt", 1, Some(1)),
                file("spare", 1, Some(1)),
            ],
            &[],
        );
        let order: Vec<&str> = plan.steps.iter().map(|s| s.rel.as_str()).collect();
        let at = |rel: &str| order.iter().position(|r| *r == rel).expect(rel);

        // The property, not one particular order that satisfies it: several
        // orders are correct, and a test pinned to one of them fails the day
        // the sort is made stabler for a reason that has nothing to do with
        // safety. What has to hold is that nothing is removed before what is
        // inside it.
        for step in plan
            .steps
            .iter()
            .filter(|s| s.act == Act::Delete && s.is_dir)
        {
            for inside in plan
                .steps
                .iter()
                .filter(|s| s.act == Act::Delete && s.rel.starts_with(&format!("{}/", step.rel)))
            {
                assert!(
                    at(&inside.rel) < at(&step.rel),
                    "{} must go before {}: {order:?}",
                    inside.rel,
                    step.rel
                );
            }
        }
        assert!(
            at("new") < at("new/deep.txt"),
            "a folder is made before anything lands in it: {order:?}"
        );
        assert!(
            at("new/deep.txt") < at("old"),
            "and every copy is before every delete: {order:?}"
        );
    }

    #[test]
    fn a_clash_protects_what_is_inside_it_on_both_sides() {
        // The dialog said "not touched: docs — Owlery will not choose between
        // them" and then emptied it. Every file under a clashing name was
        // missing from the source walk, and the mirror read missing as gone.
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[file("docs", 3, Some(9)), file("keep.txt", 1, Some(1))],
            &[
                dir("docs"),
                file("docs/a.txt", 5, Some(1)),
                file("docs/b.txt", 5, Some(1)),
                file("keep.txt", 1, Some(1)),
            ],
            &[],
        );
        assert!(
            plan.steps.iter().all(|s| s.act != Act::Delete),
            "nothing under a name the two sides disagree about may be removed: {:?}",
            plan.steps
        );
        assert!(held_for(&plan, "docs/a.txt").is_some());
        assert!(held_for(&plan, "docs").is_some());
    }

    #[test]
    fn a_source_folder_that_could_not_be_read_protects_its_opposite_number() {
        // Both walks report a directory they cannot list as a *leaf* rather
        // than failing the whole walk — right for a copy, and read by a mirror
        // as "the source has nothing in there". A permission error on one
        // folder would empty the matching one on the server.
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            // `secrets` came back as a file, which is what an unlistable
            // directory looks like from here.
            &[file("secrets", 0, None)],
            &[
                dir("secrets"),
                file("secrets/a", 1, Some(1)),
                file("secrets/b", 1, Some(1)),
            ],
            &[],
        );
        assert!(plan.steps.iter().all(|s| s.act != Act::Delete));
        assert!(matches!(
            held_for(&plan, "secrets/a").map(|h| &h.why),
            Some(Reason::NotLookedIn(_))
        ));
    }

    #[test]
    fn a_folder_still_holding_something_is_not_offered_for_removal() {
        // `SSH_FXP_RMDIR` would refuse it, which is the right refusal in the
        // wrong place: a plan that lists a step it can already know cannot
        // succeed is a plan the user cannot read.
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[file("keep.txt", 1, Some(1))],
            &[
                file("keep.txt", 1, Some(1)),
                dir("logs"),
                dir("logs/old"),
                file("logs/old/.env", 1, Some(1)),
                file("logs/old/go.txt", 1, Some(1)),
            ],
            &[".env".to_owned()],
        );
        let deleted: Vec<&str> = plan
            .steps
            .iter()
            .filter(|s| s.act == Act::Delete)
            .map(|s| s.rel.as_str())
            .collect();
        assert_eq!(
            deleted,
            vec!["logs/old/go.txt"],
            "the protected file stays, and so does every folder above it"
        );
        // To a fixpoint: sparing `logs/old` spares `logs` too, or the
        // grandparent proposes a removal that cannot happen.
        assert_eq!(
            held_for(&plan, "logs").map(|h| &h.why),
            Some(&Reason::HoldsSomethingKept)
        );
        assert_eq!(
            held_for(&plan, "logs/old").map(|h| &h.why),
            Some(&Reason::HoldsSomethingKept)
        );
    }

    #[test]
    fn an_exclude_pattern_matches_the_way_gitignore_does() {
        assert!(excluded("notes/secret.env", "*.env"));
        assert!(excluded(".git/config", ".git"));
        assert!(excluded("a/node_modules/b/c.js", "node_modules"));
        assert!(excluded("build/out.o", "build/*"));
        assert!(excluded("a/b/c/deep.log", "**/*.log"));
        assert!(!excluded("notes/env.txt", "*.env"));
        assert!(!excluded("gitignore", ".git"));
        assert!(
            !excluded("a/b.txt", ""),
            "an empty pattern excludes nothing"
        );
        // `*` does not cross a slash unless it is doubled — but excluding
        // `build/deep` excludes what is *inside* it, so a path under a matched
        // prefix is still out. Anything else makes the exclusion a trap: the
        // dialog promises that what you leave out is protected from being
        // deleted over there, and a rule that held `build/deep` while letting a
        // mirror delete `build/deep/out.o` would be breaking that promise in
        // the exact words it was made in.
        assert!(excluded("build/deep/out.o", "build/*"));
        assert!(excluded("build/deep/out.o", "build/**"));
        assert!(!excluded("builds/deep/out.o", "build/*"));
    }

    #[test]
    fn a_trailing_slash_excludes_the_folder_and_what_is_in_it() {
        // The way a .gitignore writes a folder, and the way the dialog's own
        // hint invites people to write one. It used to exclude nothing at all,
        // so a mirror deleted what the screen said was protected (2026-12-09).
        assert!(excluded("uploads", "uploads/"));
        assert!(excluded("uploads/a.jpg", "uploads/"));
        assert!(excluded(
            "wp-content/uploads/2024/a.jpg",
            "wp-content/uploads/"
        ));
        assert!(excluded("site/uploads/a.jpg", "uploads/"));
        assert!(excluded("wp-content/uploads/a.jpg", "/wp-content/uploads/"));
        assert!(!excluded("uploads2/a.jpg", "uploads/"));
        assert!(!excluded("a.txt", "/"), "a bare slash names nothing");
    }

    #[test]
    fn a_folder_excluded_with_a_trailing_slash_survives_a_mirror() {
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[file("index.php", 1, Some(1))],
            &[
                file("index.php", 1, Some(1)),
                dir("wp-content"),
                dir("wp-content/uploads"),
                file("wp-content/uploads/a.jpg", 1, Some(1)),
            ],
            &["wp-content/uploads/".to_owned()],
        );
        assert!(
            find(&plan, "wp-content/uploads/a.jpg").is_none(),
            "not deleted"
        );
        assert!(find(&plan, "wp-content/uploads").is_none(), "not deleted");
        assert!(
            find(&plan, "wp-content").is_none(),
            "a folder holding something excluded is not removed either"
        );
    }

    #[test]
    fn a_pattern_full_of_stars_answers_at_once() {
        // The matcher used to try every split point recursively: ten `**e`
        // took two seconds on one path, and the patterns can come from an
        // agent. Linear in path times pattern now.
        let pattern = format!("{}/Z", "**e".repeat(40));
        let path = "e".repeat(200);
        let started = std::time::Instant::now();
        assert!(!excluded(&path, &pattern));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn stars_still_mean_what_they_meant() {
        assert!(glob("a.env", "*.env"));
        assert!(!glob("a/b.env", "*.env"), "one star stops at a slash");
        assert!(glob("a/b.env", "**.env"));
        assert!(glob("a/b/c.log", "**/*.log"));
        assert!(!glob("c.log", "**/*.log"));
        assert!(glob("", "*"));
        assert!(glob("", "**"));
        assert!(!glob("x", ""));
        assert!(glob("née/é.txt", "n*/*.txt"), "characters, not bytes");
    }

    #[test]
    fn names_that_differ_only_by_case_are_held_rather_than_deleted() {
        // `report.pdf` renamed to `Report.pdf` locally, mirrored to a server
        // whose filesystem ignores case: copying `Report.pdf` replaces the same
        // file `report.pdf` is, and then deleting `report.pdf` deletes it.
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[file("Report.pdf", 1, Some(2))],
            &[file("report.pdf", 1, Some(1))],
            &[],
        );
        assert!(find(&plan, "report.pdf").is_none(), "not deleted");
        assert!(find(&plan, "Report.pdf").is_none(), "not copied over it");
        assert!(matches!(
            held_for(&plan, "report.pdf").map(|h| &h.why),
            Some(Reason::CaseOnly(other)) if other == "Report.pdf"
        ));
        assert!(matches!(
            held_for(&plan, "Report.pdf").map(|h| &h.why),
            Some(Reason::CaseOnly(other)) if other == "report.pdf"
        ));
    }

    #[test]
    fn an_excluded_file_on_the_destination_is_protected_from_a_mirror() {
        // The whole point of excluding `.env` is that the one over there
        // survives. Treating an exclusion as "ignore" rather than "protect"
        // would make the pattern that was supposed to save the file be the
        // reason it was deleted.
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[file("app.js", 1, Some(1))],
            &[file("app.js", 1, Some(1)), file(".env", 1, Some(1))],
            &[".env".to_owned()],
        );
        assert!(find(&plan, ".env").is_none(), "not deleted");
        assert_eq!(
            held_for(&plan, ".env").map(|h| &h.why),
            Some(&Reason::Excluded(".env".to_owned()))
        );
    }

    #[test]
    fn the_summary_names_deletions_first() {
        // Three different things to agree to, and a single total hides the only
        // one that can lose anything.
        let plan = plan(
            Way::ToRemote,
            Mode::Mirror,
            &[file("new", 1, Some(2)), file("changed", 5, Some(9))],
            &[file("changed", 4, Some(1)), file("gone", 1, Some(1))],
            &[],
        );
        assert_eq!(
            plan.summary(),
            "On the server: delete 1, replace 1, copy 1 new items."
        );
    }

    #[test]
    fn the_folders_made_are_the_ones_the_ticked_files_need() {
        // A folder row is in the plan only because something goes in it, so
        // unticking one while leaving its contents ticked is not a decision —
        // it is a way to make every file under it fail with "no such file or
        // directory", which reads as the sync being broken rather than as
        // obedience.
        let steps = [
            Step {
                rel: "assets".to_owned(),
                is_dir: true,
                act: Act::Copy,
                why: Why::Missing,
                bytes: 0,
                // Unticked, and so not passed to `folders_needed` at all — the
                // caller filters first. It is here to show that the file below
                // is what puts the folder back.
                ticked: false,
            },
            Step {
                rel: "assets/deep/beta.txt".to_owned(),
                is_dir: false,
                act: Act::Copy,
                why: Why::Missing,
                bytes: 4,
                ticked: true,
            },
        ];
        let ticked: Vec<Step> = steps.iter().filter(|s| s.ticked).cloned().collect();
        assert_eq!(folders_needed(&ticked), vec!["assets/deep".to_owned()]);

        // A folder with nothing under it is still made: somebody ticking an
        // empty folder means it.
        let empty = vec![Step {
            rel: "logs".to_owned(),
            is_dir: true,
            act: Act::Copy,
            why: Why::Missing,
            bytes: 0,
            ticked: true,
        }];
        assert_eq!(folders_needed(&empty), vec!["logs".to_owned()]);

        // A file at the top needs no folder at all, and a deletion needs none
        // either.
        let top = vec![
            Step {
                rel: "a.txt".to_owned(),
                is_dir: false,
                act: Act::Copy,
                why: Why::Missing,
                bytes: 1,
                ticked: true,
            },
            Step {
                rel: "old/gone.txt".to_owned(),
                is_dir: false,
                act: Act::Delete,
                why: Why::Extra,
                bytes: 1,
                ticked: true,
            },
        ];
        assert!(folders_needed(&top).is_empty());
    }

    #[test]
    fn folders_come_out_shallowest_first() {
        let steps = vec![
            Step {
                rel: "a/b/c/deep.txt".to_owned(),
                is_dir: false,
                act: Act::Copy,
                why: Why::Missing,
                bytes: 1,
                ticked: true,
            },
            Step {
                rel: "a/shallow.txt".to_owned(),
                is_dir: false,
                act: Act::Copy,
                why: Why::Missing,
                bytes: 1,
                ticked: true,
            },
        ];
        assert_eq!(
            folders_needed(&steps),
            vec!["a".to_owned(), "a/b/c".to_owned()]
        );
    }

    #[test]
    fn what_was_queued_names_the_deletions_separately() {
        assert_eq!(queued_line(3, 0, "/srv/www"), "Queued 3 items → /srv/www");
        assert_eq!(
            queued_line(0, 1, "/srv/www"),
            "Queued 1 item to be deleted in /srv/www"
        );
        assert_eq!(
            queued_line(2, 4, "/srv/www"),
            "Queued 2 items → /srv/www, and 4 to be deleted there"
        );
        assert_eq!(queued_line(0, 0, "/srv/www"), "Nothing was queued.");
    }

    #[test]
    fn a_plan_is_about_a_destination_whichever_way_it_goes() {
        assert_eq!(Way::ToRemote.destination(), "the server");
        assert_eq!(Way::ToLocal.destination(), "this machine");
        assert_eq!(Way::ToRemote.source(), Way::ToLocal.destination());
        let down = plan(
            Way::ToLocal,
            Mode::Additive,
            &[file("a", 1, Some(1))],
            &[],
            &[],
        );
        assert!(down.summary().contains("this machine"));
    }
}
