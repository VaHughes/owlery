// SPDX-License-Identifier: GPL-3.0-or-later

//! Turning "these rows, to over there" into a list of jobs.
//!
//! The window's transfer story is one file per queue job — that is what makes
//! progress, resume, retry and cancel work per item, and a directory job would
//! be a black box with a single bar. So a directory is expanded here into the
//! files inside it and the directories those files need, and the queue shows
//! what it always shows.
//!
//! Pure, and tested without a display or a network: walking a tree is IO and
//! lives in the panes, but *what to do with what was found* is a decision, and
//! decisions live on this side of the seam. The rules it encodes:
//!
//! - Empty directories are created, not skipped. Copying a folder and getting a
//!   different folder back is the kind of quiet wrong a file manager must not do.
//! - Parents are created before children, because a server asked to make
//!   `a/b/c` before `a/b` will refuse.
//! - Nothing escapes the destination. A walker that returned `../etc/passwd`
//!   would otherwise write outside the folder the user pointed at.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use owlery_transport::Entry;

use crate::browse_view::child_of;

pub use owlery_daemon::sync_plan::{Facts, Found};

/// The one line the conflict dialog puts under a file's name.
///
/// The dialog has always said *that* something is already there and never
/// *what*, which leaves the user answering "replace it?" with no way to tell
/// whether they are about to lose an hour's work or overwrite a copy of the
/// same thing. That is why there is a compare side.
///
/// Sizes always; the age only when both listings gave one. SFTP's attributes
/// are optional, so "we were not told" is a real state and is said in those
/// words — a dialog that silently omitted the age would read as "these were
/// changed at the same time", which is the one reading that could lose work.
#[must_use]
pub fn comparison_line(incoming: Facts, existing: Facts) -> String {
    use crate::browse_view::human_size;

    let sizes = if incoming.len == existing.len {
        format!("both {}", human_size(incoming.len))
    } else {
        format!(
            "{} replacing {}",
            human_size(incoming.len),
            human_size(existing.len)
        )
    };

    match (incoming.modified, existing.modified) {
        (Some(new), Some(old)) => {
            let gap = new - old;
            // A tolerance is deliberately *not* applied here, for the same
            // reason `compare` refuses one: a window that called a file edited
            // inside it "the same age" would be hiding the only difference the
            // user came to look at.
            let age = if gap == 0 {
                "same age".to_owned()
            } else if gap > 0 {
                format!("{} newer", human_gap(gap))
            } else {
                format!("{} older", human_gap(-gap))
            };
            format!("{sizes} · the incoming one is {age}")
        }
        // Said, not omitted. The absence is the fact.
        _ => format!("{sizes} · no date to compare"),
    }
}

/// A gap in seconds, in the coarsest unit that still says something.
fn human_gap(seconds: i64) -> String {
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    let plural = |n: i64, unit: &str| {
        if n == 1 {
            format!("1 {unit}")
        } else {
            format!("{n} {unit}s")
        }
    };
    match seconds {
        s if s < MINUTE => plural(s, "second"),
        s if s < HOUR => plural(s / MINUTE, "minute"),
        s if s < DAY => plural(s / HOUR, "hour"),
        s => plural(s / DAY, "day"),
    }
}

/// What the window should do, in order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    /// Absolute destination directories, shallowest first.
    pub dirs: Vec<String>,
    /// `(source, destination)`, both absolute.
    pub files: Vec<(String, String)>,
}

impl Plan {
    /// True when there is nothing to do — a selection of empty nothing, or a
    /// walk that found no files and no directories.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.dirs.is_empty() && self.files.is_empty()
    }

    /// How many queue jobs this becomes. Directories are not jobs; they are
    /// made before the jobs are enqueued.
    #[must_use]
    pub fn job_count(&self) -> usize {
        self.files.len()
    }
}

/// Build the plan for moving `found` from `src_dir` to `dst_dir`.
///
/// `found` is everything the walker turned up beneath the selected rows, named
/// relative to `src_dir`. Both directories are absolute and POSIX; the local
/// side is POSIX too on the only platform this ships to.
#[must_use]
pub fn plan(src_dir: &str, dst_dir: &str, found: &[Found]) -> Plan {
    let mut dirs = BTreeSet::new();
    let mut files = Vec::new();

    for item in found {
        if !is_contained(&item.rel) {
            // A walker should never produce these. Refusing here anyway is
            // cheap, and the alternative is writing outside the folder the user
            // pointed at because something upstream got clever about symlinks.
            continue;
        }
        if item.is_dir {
            // Every directory, including the empty ones — copying a folder and
            // getting a different folder back is not copying it.
            dirs.insert(child_of(dst_dir, &item.rel));
        } else {
            // Every ancestor, not just the immediate parent. Both destinations
            // happen to create parents for us, but a plan that only works
            // because its executor is recursive is a plan that cannot be read
            // to find out what will happen — and `summary` would undercount.
            for ancestor in ancestors(&item.rel) {
                dirs.insert(child_of(dst_dir, &ancestor));
            }
            files.push((child_of(src_dir, &item.rel), child_of(dst_dir, &item.rel)));
        }
    }

    // Shallowest first. `BTreeSet` orders lexicographically, which puts `a`
    // before `a/b` for any prefix — but not `ab` before `a/b`, so sort by depth
    // explicitly rather than relying on a coincidence of `/` being 0x2f.
    let mut dirs: Vec<String> = dirs.into_iter().collect();
    dirs.sort_by_key(|d| (d.matches('/').count(), d.clone()));

    Plan { dirs, files }
}

/// Check the destination before creating anything. Visit a subfolder only
/// when a successful listing of its parent says it exists. Keep every name
/// in those listings so that “Keep both” can avoid numbered siblings too.
pub struct DestinationCheck {
    pending: VecDeque<String>,
    dirs: BTreeSet<String>,
    files: BTreeSet<String>,
    existing: BTreeMap<String, Facts>,
}

impl DestinationCheck {
    pub fn new(root: &str, plan: &Plan) -> Self {
        Self {
            pending: VecDeque::from([root.to_owned()]),
            dirs: plan.dirs.iter().cloned().collect(),
            files: plan.files.iter().map(|(_, dest)| dest.clone()).collect(),
            existing: BTreeMap::new(),
        }
    }

    pub(crate) fn next_dir(&mut self) -> Option<String> {
        self.pending.pop_front()
    }

    pub(crate) fn see(&mut self, dir: &str, entry: &Entry) -> Result<(), String> {
        let path = child_of(dir, &entry.name);
        if entry.is_link_or_special() && (self.dirs.contains(&path) || self.files.contains(&path)) {
            return Err(format!(
                "A link or special file occupies {path}. Choose another destination."
            ));
        }
        if self.dirs.contains(&path) {
            if !entry.is_dir {
                return Err(format!(
                    "A file or link blocks the destination folder {path}. Choose another folder."
                ));
            }
            if !self.existing.contains_key(&path) {
                self.pending.push_back(path.clone());
            }
        } else if entry.is_dir && self.files.contains(&path) {
            return Err(format!(
                "A folder already has the file name {path}. Choose another destination."
            ));
        }
        self.existing.insert(
            path,
            Facts {
                len: entry.len,
                modified: entry.modified,
            },
        );
        Ok(())
    }

    pub(crate) fn finish(self) -> BTreeMap<String, Facts> {
        self.existing
    }
}

/// Whether a relative path stays inside the directory it is relative to.
fn is_contained(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && !rel
            .split('/')
            .any(|s| s == ".." || s == "." || s.is_empty())
}

/// Every directory above `rel`, shallowest first: `a/b/c.txt` gives `a`, `a/b`.
fn ancestors(rel: &str) -> Vec<String> {
    let parts: Vec<&str> = rel.split('/').collect();
    (1..parts.len()).map(|i| parts[..i].join("/")).collect()
}

/// A plan split by what is already at the destination.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Split {
    /// Destinations with nothing there. Safe to queue without asking.
    pub fresh: Vec<(String, String)>,
    /// Destinations that already hold a file. Every one of these would be
    /// replaced, and the user has not said they want that.
    pub clashing: Vec<(String, String)>,
}

/// Divide a plan's files by whether the destination already exists.
///
/// The whole reason this exists: staging through `.filepart` and renaming means
/// an existing file is replaced without a word. That is the failure
/// user research puts at the top — "it never eats their work" is why people
/// stay with clients they otherwise dislike — and it is not something to
/// discover after the fact.
#[must_use]
pub fn split(files: &[(String, String)], existing: &BTreeSet<String>) -> Split {
    let mut out = Split::default();
    for pair in files {
        if existing.contains(&pair.1) {
            out.clashing.push(pair.clone());
        } else {
            out.fresh.push(pair.clone());
        }
    }
    out
}

/// The names at stake, for a dialog that has to fit on a screen.
///
/// Named files, not a bare count: "3 files already exist" is a number to agree
/// with, while seeing `index.html` in the list is a chance to notice. Capped
/// because a hundred names is a wall, and the count carries the rest.
#[must_use]
pub fn name_sample(files: &[(String, String)], limit: usize) -> String {
    let names: Vec<&str> = files
        .iter()
        .map(|(_, dst)| dst.rsplit('/').next().unwrap_or(dst.as_str()))
        .take(limit)
        .collect();
    let listed = names.join(", ");
    match files.len().checked_sub(limit) {
        Some(0) | None => listed,
        Some(more) => format!("{listed}, and {more} more"),
    }
}

/// The question to put to the user when something is already there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub title: String,
    pub detail: String,
    /// What happens to the file being replaced.
    ///
    /// This sentence used to say there was no undo, because there was not. The
    /// safety rails landed and it changed in the same commit, which is the whole
    /// point of a test asserting the wording: a promise about the user's files
    /// must not be able to drift from what the code does, in either direction.
    pub warning: String,
}

#[must_use]
pub fn conflict(clashing: &[(String, String)], total: usize) -> Conflict {
    let n = clashing.len();
    let title = if n == 1 {
        format!(
            "{} already exists",
            clashing[0].1.rsplit('/').next().unwrap_or(&clashing[0].1)
        )
    } else {
        format!("{n} files already exist")
    };

    let detail = if n == total {
        format!(
            "Everything you selected is already there: {}.",
            name_sample(clashing, 6)
        )
    } else {
        format!(
            "{n} of {total} would be replaced: {}.",
            name_sample(clashing, 6)
        )
    };

    Conflict {
        title,
        detail,
        // The size limit is named rather than glossed. "Usually recoverable"
        // is not something to tell someone about their own files.
        warning: "Owlery keeps a copy of whatever it replaces, so this can be undone — \
                  for files under 256 MB."
            .to_owned(),
    }
}

/// The files to transfer when the user answered file by file.
///
/// Everything that was never in question, plus exactly the destinations they
/// ticked. Written here rather than in the dialog because it is the step that
/// decides which of the user's files get overwritten, and that belongs
/// somewhere a test can reach it.
#[must_use]
pub fn chosen(split: &Split, replace: &BTreeSet<String>) -> Vec<(String, String)> {
    let mut out = split.fresh.clone();
    out.extend(
        split
            .clashing
            .iter()
            .filter(|(_, dest)| replace.contains(dest))
            .cloned(),
    );
    out
}

/// A destination like `dest` that nothing is using.
///
/// `dest (2).txt`, then `(3)`, and so on. The counter goes *before* the
/// extension, because a file called `report.txt (2)` is one the desktop no
/// longer knows how to open.
///
/// Where the extension starts is decided by taking the trailing dot-separated
/// components that look like extensions — short and alphanumeric — rather than
/// splitting at the last dot. `archive.tar.gz` becomes `archive (2).tar.gz`
/// rather than `archive.tar (2).gz`, which is the answer a person would give.
#[must_use]
pub fn free_name(dest: &str, taken: &BTreeSet<String>) -> String {
    if !taken.contains(dest) {
        return dest.to_owned();
    }
    let (dir, name) = match dest.rfind('/') {
        Some(cut) => (&dest[..=cut], &dest[cut + 1..]),
        None => ("", dest),
    };
    let (stem, ext) = split_extension(name);
    // Bounded, so a directory holding thousands of near-identical names cannot
    // turn one drop into an unbounded search. Past the cap the name carries the
    // clash rather than pretending to have resolved it — and the destination
    // still does not exist, so nothing is overwritten either way.
    for n in 2..=999 {
        let candidate = format!("{dir}{stem} ({n}){ext}");
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    format!("{dir}{stem} ({}){ext}", uniquish(dest))
}

/// Split a file name into the part to number and the extensions to keep.
fn split_extension(name: &str) -> (&str, &str) {
    // A leading dot is part of the name, not an extension: `.bashrc` numbers as
    // `.bashrc (2)`, never as ` (2).bashrc`.
    let searchable = name.strip_prefix('.').map_or(name, |_| &name[1..]);
    let offset = name.len() - searchable.len();
    let mut start = name.len();
    for (at, part) in searchable.match_indices('.') {
        let _ = part;
        let rest = &searchable[at + 1..];
        if rest.is_empty() || rest.split('.').any(|c| !looks_like_extension(c)) {
            continue;
        }
        start = offset + at;
        break;
    }
    name.split_at(start)
}

/// Whether one dot-separated component reads as a file extension.
fn looks_like_extension(part: &str) -> bool {
    !part.is_empty() && part.len() <= 4 && part.chars().all(|c| c.is_ascii_alphanumeric())
}

/// A short stable suffix for the case where numbering ran out.
fn uniquish(seed: &str) -> String {
    // Not cryptographic and does not need to be: it only has to differ from the
    // 998 names already tried.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in seed.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:x}")
}

/// Rewrite every clashing destination to one that is free.
///
/// The names already planned count as taken as well as the ones on the server:
/// two files that both want `report (2).txt` would otherwise be given it, and
/// the second would overwrite the first — which is the exact thing the user
/// pressed this button to avoid.
#[must_use]
pub fn kept_both(split: &Split, existing: &BTreeSet<String>) -> Vec<(String, String)> {
    let mut taken = existing.clone();
    for (_, dest) in &split.fresh {
        taken.insert(dest.clone());
    }
    let mut out = split.fresh.clone();
    for (src, dest) in &split.clashing {
        let free = free_name(dest, &taken);
        taken.insert(free.clone());
        out.push((src.clone(), free));
    }
    out
}

/// What the button that closes the per-file dialog should say.
///
/// It reads back the decision rather than naming the action — "Replace 3 files"
/// is checkable against the ticks in front of you, where "Continue" is not. And
/// with nothing ticked it says so plainly, because that is the state a user who
/// pressed Enter without reading will be in, and they are entitled to know it
/// cost them nothing.
#[must_use]
pub fn continue_label(ticked: usize) -> String {
    match ticked {
        0 => "Skip all of them".to_owned(),
        1 => "Replace 1 file".to_owned(),
        n => format!("Replace {n} files"),
    }
}

/// What to tell the user before it happens.
///
/// Said up front because a selection can expand enormously — one row can be
/// four thousand files — and a queue that suddenly has four thousand entries in
/// it, with no moment where anyone said so, is indistinguishable from a bug.
#[must_use]
pub fn summary(plan: &Plan) -> String {
    let files = plan.files.len();
    let dirs = plan.dirs.len();
    if files == 0 && dirs == 0 {
        return "Nothing to transfer.".to_owned();
    }
    let f = if files == 1 { "file" } else { "files" };
    if dirs == 0 {
        return format!("{files} {f}");
    }
    let d = if dirs == 1 { "folder" } else { "folders" };
    if files == 0 {
        return format!("{dirs} empty {d}");
    }
    format!("{files} {f} in {dirs} {d}")
}

/// What each file [`plan`] would copy is, keyed by where it would land.
///
/// Built by the same rule as `plan`, so the two cannot disagree. The window
/// used to zip `plan.files` against the walk's files in order, and `plan`
/// leaves out what is not contained in the folder, so after the first such
/// entry every "replace this?" line described a different file (2026-12-09).
#[must_use]
pub fn incoming(dst_dir: &str, found: &[Found]) -> std::collections::BTreeMap<String, Facts> {
    found
        .iter()
        .filter(|f| !f.is_dir && is_contained(&f.rel))
        .map(|f| (child_of(dst_dir, &f.rel), f.facts()))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn each_replace_question_describes_its_own_file() {
        let f = |rel: &str, len| Found {
            rel: rel.to_owned(),
            is_dir: false,
            len,
            modified: None,
        };
        // The second entry is one `plan` leaves out; zipping in order gave
        // `b.txt` the facts of `../escape` and `c.txt` those of `b.txt`.
        let found = [
            f("a.txt", 1),
            f("../escape", 2),
            f("b.txt", 3),
            f("c.txt", 4),
        ];
        let plan = plan("/src", "/dst", &found);
        let incoming = incoming("/dst", &found);
        assert_eq!(incoming.len(), plan.files.len());
        for (rel, len) in [("a.txt", 1), ("b.txt", 3), ("c.txt", 4)] {
            assert_eq!(incoming[&format!("/dst/{rel}")].len, len, "{rel}");
        }
    }

    use super::*;

    #[test]
    fn the_conflict_line_says_which_copy_is_newer() {
        let line = comparison_line(
            Facts {
                len: 4096,
                modified: Some(1_700_000_000),
            },
            Facts {
                len: 2048,
                modified: Some(1_699_913_600),
            },
        );
        // 86400 seconds apart.
        assert_eq!(
            line,
            "4.0 KB replacing 2.0 KB · the incoming one is 1 day newer"
        );
    }

    #[test]
    fn overwriting_with_something_older_says_so_plainly() {
        // The case the dialog exists for: about to replace an hour's work with
        // a stale copy, and nothing on screen said which was which.
        let line = comparison_line(
            Facts {
                len: 100,
                modified: Some(1_000),
            },
            Facts {
                len: 100,
                modified: Some(4_600),
            },
        );
        assert!(line.contains("1 hour older"), "{line}");
        assert!(line.contains("both 100 B"), "{line}");
    }

    #[test]
    fn a_missing_date_is_said_rather_than_left_out() {
        // Omitting it would read as "changed at the same time", which is the
        // one reading that can lose work. SFTP's attributes are optional, so
        // this is a real state and not a defect.
        for (a, b) in [(None, Some(5)), (Some(5), None), (None, None)] {
            let line = comparison_line(
                Facts {
                    len: 1,
                    modified: a,
                },
                Facts {
                    len: 2,
                    modified: b,
                },
            );
            assert!(line.contains("no date to compare"), "{line}");
        }
    }

    #[test]
    fn an_identical_pair_is_not_dressed_up_as_a_difference() {
        let line = comparison_line(
            Facts {
                len: 10,
                modified: Some(7),
            },
            Facts {
                len: 10,
                modified: Some(7),
            },
        );
        assert_eq!(line, "both 10 B · the incoming one is same age");
    }

    #[test]
    fn a_flat_selection_becomes_one_job_each_and_no_directories() {
        let p = plan(
            "/srv/www",
            "/home/u/site",
            &[Found::file("app.js"), Found::file("index.html")],
        );
        assert!(p.dirs.is_empty());
        assert_eq!(
            p.files,
            [
                (
                    "/srv/www/app.js".to_owned(),
                    "/home/u/site/app.js".to_owned()
                ),
                (
                    "/srv/www/index.html".to_owned(),
                    "/home/u/site/index.html".to_owned()
                ),
            ]
        );
        assert_eq!(p.job_count(), 2);
    }

    #[test]
    fn parents_come_before_children() {
        // A server asked to make `a/b/c` before `a/b` refuses, so the order
        // here is not cosmetic.
        let p = plan(
            "/src",
            "/dst",
            &[
                Found::dir("a/b/c"),
                Found::dir("a"),
                Found::dir("a/b"),
                Found::file("a/b/c/deep.txt"),
            ],
        );
        assert_eq!(p.dirs, ["/dst/a", "/dst/a/b", "/dst/a/b/c"]);
    }

    #[test]
    fn a_file_brings_its_directories_even_if_the_walk_did_not_list_them() {
        // A walker that only yields files is a perfectly reasonable walker, and
        // its output must not produce a transfer into directories that do not
        // exist.
        let p = plan("/src", "/dst", &[Found::file("a/b/c/deep.txt")]);
        assert_eq!(p.dirs, ["/dst/a", "/dst/a/b", "/dst/a/b/c"]);
        assert_eq!(
            p.files,
            [(
                "/src/a/b/c/deep.txt".to_owned(),
                "/dst/a/b/c/deep.txt".to_owned()
            )]
        );
    }

    #[test]
    fn an_empty_directory_is_still_created() {
        // Copying a folder and getting back a folder missing its empty
        // subfolders is a quiet, specific kind of wrong.
        let p = plan("/src", "/dst", &[Found::dir("logs")]);
        assert_eq!(p.dirs, ["/dst/logs"]);
        assert!(p.files.is_empty());
        assert!(!p.is_empty(), "there is still work: the folder itself");
        assert_eq!(p.job_count(), 0, "but it is not a queue job");
    }

    #[test]
    fn depth_beats_lexicographic_order() {
        // `ab` sorts before `a/b` on bytes, because `/` is 0x2f and `b` is 0x62.
        // Sorting by name alone would put a child before an unrelated parent
        // and, on the wrong tree, before its own.
        let p = plan("/src", "/dst", &[Found::dir("a/b"), Found::dir("ab")]);
        assert_eq!(p.dirs, ["/dst/ab", "/dst/a/b"]);
    }

    #[test]
    fn a_directory_named_twice_is_created_once() {
        // Three files in one new folder means three requests for that folder.
        let p = plan(
            "/src",
            "/dst",
            &[
                Found::file("new/a"),
                Found::file("new/b"),
                Found::dir("new"),
                Found::file("new/c"),
            ],
        );
        assert_eq!(p.dirs, ["/dst/new"]);
        assert_eq!(p.files.len(), 3);
    }

    #[test]
    fn nothing_escapes_the_destination() {
        // The failure this prevents is writing outside the folder the user
        // pointed at. A walker should never yield these; refusing costs
        // nothing and the alternative is unbounded.
        let p = plan(
            "/src",
            "/dst",
            &[
                Found::file("../etc/passwd"),
                Found::file("a/../../escape"),
                Found::file("/absolute"),
                Found::file(""),
                Found::file("a//b"),
                Found::file("ok.txt"),
            ],
        );
        assert_eq!(
            p.files,
            [("/src/ok.txt".to_owned(), "/dst/ok.txt".to_owned())]
        );
        assert!(p.dirs.is_empty());
    }

    #[test]
    fn the_root_is_joined_without_doubling_a_slash() {
        let p = plan("/", "/", &[Found::file("etc/hosts")]);
        assert_eq!(p.dirs, ["/etc"]);
        assert_eq!(
            p.files,
            [("/etc/hosts".to_owned(), "/etc/hosts".to_owned())]
        );
    }

    #[test]
    fn an_empty_walk_plans_nothing() {
        let p = plan("/src", "/dst", &[]);
        assert!(p.is_empty());
        assert_eq!(summary(&p), "Nothing to transfer.");
    }

    // ---- conflicts ----------------------------------------------------------

    fn pairs(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|n| (format!("/src/{n}"), format!("/dst/{n}")))
            .collect()
    }

    #[test]
    fn a_plan_is_split_by_what_is_already_there() {
        let files = pairs(&["a.txt", "b.txt", "c.txt"]);
        let existing = BTreeSet::from(["/dst/b.txt".to_owned()]);
        let split = split(&files, &existing);
        assert_eq!(split.fresh.len(), 2);
        assert_eq!(
            split.clashing,
            [("/src/b.txt".to_owned(), "/dst/b.txt".to_owned())]
        );
    }

    #[test]
    fn only_the_destination_decides_a_clash() {
        // A source path that happens to match an existing destination name is
        // not a conflict — the question is only ever what would be replaced.
        let files = pairs(&["a.txt"]);
        let existing = BTreeSet::from(["/src/a.txt".to_owned()]);
        assert!(split(&files, &existing).clashing.is_empty());
    }

    #[test]
    fn nothing_at_the_destination_means_nothing_to_ask() {
        let files = pairs(&["a.txt", "b.txt"]);
        let split = split(&files, &BTreeSet::new());
        assert_eq!(split.fresh.len(), 2);
        assert!(split.clashing.is_empty());
    }

    #[test]
    fn the_sample_names_files_rather_than_counting_them() {
        // "3 files already exist" is a number to agree with; seeing the name is
        // a chance to notice which one.
        let files = pairs(&["index.html", "app.js"]);
        assert_eq!(name_sample(&files, 5), "index.html, app.js");
    }

    #[test]
    fn a_long_list_is_capped_and_says_how_many_it_hid() {
        // A hundred names is a wall, and a wall is not read.
        let files = pairs(&["a", "b", "c", "d", "e"]);
        assert_eq!(name_sample(&files, 2), "a, b, and 3 more");
        assert_eq!(name_sample(&files, 5), "a, b, c, d, e");
        assert_eq!(name_sample(&[], 3), "");
    }

    #[test]
    fn one_clash_is_named_and_many_are_counted() {
        let one = pairs(&["index.html"]);
        assert_eq!(conflict(&one, 1).title, "index.html already exists");
        let many = pairs(&["a", "b", "c"]);
        assert_eq!(conflict(&many, 5).title, "3 files already exist");
    }

    #[test]
    fn the_detail_says_how_much_of_the_selection_is_at_stake() {
        // "3 of 40" and "all 3 of them" are different situations, and the second
        // usually means the user has already done this once.
        let some = pairs(&["a", "b", "c"]);
        assert!(conflict(&some, 40)
            .detail
            .starts_with("3 of 40 would be replaced"));
        assert!(conflict(&some, 3)
            .detail
            .starts_with("Everything you selected"));
    }

    #[test]
    fn the_warning_matches_what_the_daemon_actually_keeps() {
        // It said "no undo, replacing is permanent" until the safety rails
        // existed, and changed in the commit that built them. The limit is
        // named because "usually recoverable" is not a thing to tell someone
        // about their own files.
        let c = conflict(&pairs(&["a"]), 1);
        assert!(c.warning.contains("undone"));
        assert!(c.warning.contains("256 MB"), "the limit is real, so say it");
        assert!(
            !c.warning.contains("permanent"),
            "it is no longer permanent, and saying so would scare people off a \
             safe operation"
        );
    }

    // ---- what the user is told ----------------------------------------------

    #[test]
    fn the_summary_says_how_big_this_got() {
        // One row can expand to four thousand files, and a queue that fills up
        // with no moment where anyone said so reads as a bug.
        assert_eq!(summary(&plan("/s", "/d", &[Found::file("a")])), "1 file");
        assert_eq!(
            summary(&plan("/s", "/d", &[Found::file("a"), Found::file("b")])),
            "2 files"
        );
        assert_eq!(
            summary(&plan("/s", "/d", &[Found::file("x/a"), Found::file("x/b")])),
            "2 files in 1 folder"
        );
        assert_eq!(
            summary(&plan("/s", "/d", &[Found::dir("empty")])),
            "1 empty folder"
        );
    }
}

#[cfg(test)]
mod per_file_tests {
    use super::*;

    fn pair(name: &str) -> (String, String) {
        (format!("/local/{name}"), format!("/remote/{name}"))
    }

    fn split_of(fresh: &[&str], clashing: &[&str]) -> Split {
        Split {
            fresh: fresh.iter().map(|n| pair(n)).collect(),
            clashing: clashing.iter().map(|n| pair(n)).collect(),
        }
    }

    #[test]
    fn nothing_ticked_replaces_nothing() {
        // The state a user who pressed Enter without reading ends up in.
        let split = split_of(&["new.txt"], &["a.txt", "b.txt"]);
        let files = chosen(&split, &BTreeSet::new());
        assert_eq!(files, vec![pair("new.txt")]);
    }

    #[test]
    fn only_the_ticked_destinations_are_replaced() {
        let split = split_of(&["new.txt"], &["a.txt", "b.txt", "c.txt"]);
        let ticked: BTreeSet<String> = ["/remote/a.txt", "/remote/c.txt"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let files = chosen(&split, &ticked);
        assert_eq!(files, vec![pair("new.txt"), pair("a.txt"), pair("c.txt")]);
    }

    #[test]
    fn a_tick_for_something_not_in_question_cannot_add_a_transfer() {
        // The set comes from widgets. A stale entry must not be able to smuggle
        // a file into the queue that the plan never contained.
        let split = split_of(&["new.txt"], &["a.txt"]);
        let ticked: BTreeSet<String> = ["/remote/somewhere-else.txt".to_owned()]
            .into_iter()
            .collect();
        assert_eq!(chosen(&split, &ticked), vec![pair("new.txt")]);
    }

    #[test]
    fn ticking_everything_is_the_same_as_replace_all() {
        let split = split_of(&["new.txt"], &["a.txt", "b.txt"]);
        let all: BTreeSet<String> = split.clashing.iter().map(|(_, d)| d.clone()).collect();
        assert_eq!(
            chosen(&split, &all),
            vec![pair("new.txt"), pair("a.txt"), pair("b.txt")]
        );
    }

    #[test]
    fn the_button_reads_back_the_decision() {
        assert_eq!(continue_label(0), "Skip all of them");
        assert_eq!(continue_label(1), "Replace 1 file");
        assert_eq!(continue_label(4), "Replace 4 files");
    }
}

#[cfg(test)]
mod keep_both_tests {
    use super::*;

    fn taken(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_free_name_is_left_alone() {
        assert_eq!(free_name("/r/a.txt", &taken(&[])), "/r/a.txt");
    }

    #[test]
    fn the_counter_goes_before_the_extension() {
        // `report.txt (2)` is a file the desktop no longer knows how to open.
        assert_eq!(
            free_name("/r/report.txt", &taken(&["/r/report.txt"])),
            "/r/report (2).txt"
        );
    }

    #[test]
    fn it_counts_past_names_that_are_also_taken() {
        let busy = taken(&["/r/a.txt", "/r/a (2).txt", "/r/a (3).txt"]);
        assert_eq!(free_name("/r/a.txt", &busy), "/r/a (4).txt");
    }

    #[test]
    fn a_compound_extension_stays_whole() {
        // "archive.tar (2).gz" is not what a person would call this.
        assert_eq!(
            free_name("/r/archive.tar.gz", &taken(&["/r/archive.tar.gz"])),
            "/r/archive (2).tar.gz"
        );
    }

    #[test]
    fn a_dot_in_the_middle_of_a_name_is_not_an_extension() {
        // The trailing components have to *look* like extensions, or every
        // version number in a filename would be treated as one.
        assert_eq!(
            free_name("/r/owlery-1.2.3-linux", &taken(&["/r/owlery-1.2.3-linux"])),
            "/r/owlery-1.2.3-linux (2)"
        );
    }

    #[test]
    fn a_dotfile_numbers_after_its_name_not_before_it() {
        assert_eq!(
            free_name("/r/.bashrc", &taken(&["/r/.bashrc"])),
            "/r/.bashrc (2)"
        );
    }

    #[test]
    fn a_name_with_no_extension_still_gets_a_number() {
        assert_eq!(
            free_name("/r/README", &taken(&["/r/README"])),
            "/r/README (2)"
        );
    }

    #[test]
    fn a_file_at_the_root_has_no_directory_to_lose() {
        assert_eq!(free_name("a.txt", &taken(&["a.txt"])), "a (2).txt");
    }

    #[test]
    fn two_files_wanting_the_same_free_name_do_not_get_it() {
        // The failure this prevents: both are renamed to `report (2).txt` and
        // the second overwrites the first — the exact thing the user pressed
        // "keep both" to avoid.
        let split = Split {
            fresh: Vec::new(),
            clashing: vec![
                ("/a/report.txt".to_owned(), "/r/report.txt".to_owned()),
                ("/b/report.txt".to_owned(), "/r/report.txt".to_owned()),
            ],
        };
        let files = kept_both(&split, &taken(&["/r/report.txt"]));
        assert_eq!(
            files,
            vec![
                ("/a/report.txt".to_owned(), "/r/report (2).txt".to_owned()),
                ("/b/report.txt".to_owned(), "/r/report (3).txt".to_owned()),
            ]
        );
    }

    #[test]
    fn a_rename_cannot_land_on_a_file_this_transfer_is_about_to_create() {
        // `report (2).txt` is not on the server, but it is in the plan.
        let split = Split {
            fresh: vec![("/a/x".to_owned(), "/r/report (2).txt".to_owned())],
            clashing: vec![("/a/report.txt".to_owned(), "/r/report.txt".to_owned())],
        };
        let files = kept_both(&split, &taken(&["/r/report.txt"]));
        assert_eq!(files[1].1, "/r/report (3).txt");
    }

    #[test]
    fn keeping_both_replaces_nothing() {
        let split = Split {
            fresh: vec![("/a/new".to_owned(), "/r/new".to_owned())],
            clashing: vec![("/a/a.txt".to_owned(), "/r/a.txt".to_owned())],
        };
        let existing = taken(&["/r/a.txt"]);
        for (_, dest) in kept_both(&split, &existing) {
            assert!(!existing.contains(&dest), "{dest} would be overwritten");
        }
    }
}
