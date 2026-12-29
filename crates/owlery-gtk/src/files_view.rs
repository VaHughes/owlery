// SPDX-License-Identifier: GPL-3.0-or-later

//! Deleting, renaming and making a folder, as decisions rather than widgets.
//!
//! Fourth module on the seam [`crate::hostkey_view`] established: what the
//! screen says, and what the user is allowed to do about it, is decided here
//! and run by `cargo test` with no display. The widgets render this and nothing
//! else.
//!
//! It matters more here than anywhere except the host-key alarm. Every other
//! action in this window can be taken back by doing it again — navigate
//! somewhere else, transfer the file the other way. These three are the ones
//! where getting the question wrong loses something, so the question is a
//! value, and the answer to "does this warn about the right files" is a test
//! rather than a demonstration.
//!
//! Three rules live here:
//!
//! - **A directory comes apart, it is not removed whole.** The plan is the
//!   files inside it and then the directories, deepest first — the same shape
//!   as [`crate::transfer_plan`], for the same reason: one operation per file
//!   is what makes progress, cancellation and *keeping what was deleted* work
//!   per item. There is no recursive delete anywhere below this line.
//! - **The confirmation names what cannot be undone.** A copy is kept below the
//!   snapshot ceiling and not above it, so the dialog counts the files that are
//!   over it and says so. Asking someone to agree to a loss it had not
//!   mentioned is the failure this whole feature exists to avoid.
//! - **A name is checked before it is used.** A rename to `../etc/passwd` is
//!   not a rename, and a rename to `""` is not a name.

use crate::browse_view::{human_size, parent_of};
use crate::transfer_plan::Found;

/// A successful queue reply confirms acceptance only. A local delete is
/// different because the daemon performs it before replying.
#[derive(Clone, Copy)]
pub(crate) enum Batch {
    Copy,
    Move,
    Folders,
    LocalDelete,
    RemoteDelete,
    Sync,
}

impl Batch {
    pub(crate) fn stopped(self, done: usize, total: usize) -> String {
        match self {
            Self::LocalDelete => format!("Deleted {done} of {total} items. Check History before retrying."),
            Self::RemoteDelete => format!("Queued {done} of {total} deletions. Check Transfers before retrying."),
            Self::Folders => format!("Prepared {done} of {total} folders. Check the destination before retrying."),
            Self::Copy => format!("Queued {done} of {total} files. Check Transfers before retrying."),
            Self::Move => format!("Queued {done} of {total} move steps. Check Transfers before retrying."),
            Self::Sync => format!("Accepted {done} of {total} sync steps. Check History and Transfers before retrying."),
        }
    }
}

#[cfg(test)]
mod batch_tests {
    use super::Batch;

    #[test]
    fn an_interruption_distinguishes_changes_on_disk_from_accepted_jobs() {
        assert!(Batch::LocalDelete
            .stopped(1, 2)
            .starts_with("Deleted 1 of 2"));
        for operation in [Batch::RemoteDelete, Batch::Copy, Batch::Move] {
            assert!(operation.stopped(1, 2).starts_with("Queued 1 of 2"));
            assert!(operation.stopped(0, 2).contains("0 of 2"));
        }
    }
}

/// Everything a delete has to do, in the order it has to happen.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeletePlan {
    /// Absolute paths of files to remove. Order does not matter; they are
    /// independent.
    pub files: Vec<String>,
    /// Absolute paths of directories to remove, **deepest first**.
    ///
    /// The order is the whole safety argument. A server refuses to remove a
    /// directory that still has something in it, so removing the deepest first
    /// means that refusal is a working check on the plan rather than a rule
    /// nobody enforces — get the order wrong and it fails loudly instead of
    /// taking the contents with it.
    pub dirs: Vec<String>,
    /// Total bytes about to go, as the listing reported them.
    pub bytes: u64,
    /// Absolute paths of files too large for a copy to be kept.
    ///
    /// Named, not counted, because the dialog shows them: "3 of these cannot be
    /// undone" is a warning, "`dump.sql` cannot be undone" is a decision the
    /// user can actually make.
    pub unkeepable: Vec<String>,
}

impl DeletePlan {
    /// How many operations this becomes. Directories count: each is its own
    /// removal, and the queue shows every one.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len() + self.dirs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dirs.is_empty()
    }

    /// Whether every file in it can be put back.
    #[must_use]
    pub fn fully_undoable(&self) -> bool {
        self.unkeepable.is_empty()
    }
}

/// Build the plan for deleting `found` out of `dir`.
///
/// `found` is everything the walker turned up beneath the selected rows, named
/// relative to `dir` — the same input [`crate::transfer_plan::plan`] takes, so
/// one walk can answer either question.
///
/// `keep_limit` is the snapshot ceiling in bytes, read from the user's settings
/// at the moment of asking rather than held from startup: someone who has just
/// set it to zero has decided something about the delete they are looking at.
#[must_use]
pub fn delete_plan(dir: &str, found: &[Found], keep_limit: u64) -> DeletePlan {
    let mut plan = DeletePlan::default();

    for f in found {
        // A walker that returned `../etc/passwd` would otherwise delete outside
        // the folder the user pointed at. The same guard `transfer_plan` makes,
        // and the consequence of missing it is worse on this side.
        if f.rel.split('/').any(|seg| seg == ".." || seg == ".") || f.rel.starts_with('/') {
            continue;
        }
        if f.rel.is_empty() {
            continue;
        }
        let abs = crate::browse_view::child_of(dir, &f.rel);
        if f.is_dir {
            plan.dirs.push(abs);
        } else {
            plan.bytes = plan.bytes.saturating_add(f.len);
            if f.len > keep_limit {
                plan.unkeepable.push(abs.clone());
            }
            plan.files.push(abs);
        }
    }

    // Deepest first. Sorting by segment count rather than by string length: a
    // long name at the top level is not deeper than a short one three folders
    // down, and length would say it was.
    plan.dirs
        .sort_by(|a, b| depth_of(b).cmp(&depth_of(a)).then_with(|| b.cmp(a)));
    plan
}

fn depth_of(path: &str) -> usize {
    path.split('/').filter(|s| !s.is_empty()).count()
}

/// What the confirmation says.
///
/// A value rather than three format strings inside a widget, because these are
/// the sentences that have to be right — and because the promise in
/// [`Confirm::warning`] must not be able to drift from what the code does
/// without a test failing. It has drifted once already, in the conflict dialog,
/// and only a test noticed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirm {
    pub title: String,
    pub detail: String,
    /// What happens to what is being deleted — kept, or gone for good.
    pub warning: String,
    /// The label on the button that goes ahead, saying what it will do.
    ///
    /// Never a bare "Delete": the button is the last thing read before an
    /// irreversible act, and it should read back the size of that act.
    pub confirm_label: String,
    /// Whether this delete loses something for good.
    ///
    /// Decides whether the dialog wears the alarm tone, which is what spends
    /// the `danger` colour. The design reserves that colour for three
    /// things and warns that a fourth would stop it meaning anything — so a
    /// delete gets it only when it is *not* recoverable, which is the same
    /// class of fact as the other three. A delete Owlery can put back is an
    /// ordinary question with a safe default, and the conflict dialog already
    /// established what those look like.
    ///
    /// A decision, not a style: it is here so that "the alarm appears exactly
    /// when something is about to be lost" is a test rather than a thing to
    /// check by eye.
    pub alarming: bool,
}

/// Word the confirmation for `plan`, deleting out of `where_from`.
///
/// `keep_limit` of zero means the user has turned keeping off, which gets its
/// own sentence: "nothing is kept" is a different fact from "this one file is
/// too big", and reporting the second when the first is true would suggest a
/// setting they do not have.
#[must_use]
pub fn confirm(plan: &DeletePlan, where_from: &str, keep_limit: u64) -> Confirm {
    let files = plan.files.len();
    let dirs = plan.dirs.len();

    let title = if plan.len() == 1 {
        let only = plan
            .files
            .first()
            .or_else(|| plan.dirs.first())
            .map_or("", String::as_str);
        format!(
            "Delete {}?",
            crate::browse_view::printable(&crate::browse_view::basename(only))
        )
    } else {
        format!("Delete {}?", counted(files, dirs))
    };

    let detail = if plan.len() == 1 {
        format!("From {where_from}.")
    } else {
        format!(
            "{} from {where_from}{}.",
            counted(files, dirs),
            if plan.bytes > 0 {
                format!(", {} in total", human_size(plan.bytes))
            } else {
                String::new()
            }
        )
    };

    let warning = if keep_limit == 0 {
        // Their own setting, quoted back. The alternative — a generic "this
        // cannot be undone" — reads as a property of the app rather than as
        // something they can change.
        "Owlery is set to keep nothing aside, so this cannot be undone. \
         Settings (Ctrl+,) is where that ceiling lives."
            .to_owned()
    } else if plan.fully_undoable() {
        format!(
            "A copy is kept, so this can be put back from the history (Ctrl+H). \
             Nothing over {} is kept.",
            human_size(keep_limit)
        )
    } else if plan.unkeepable.len() == files && dirs == 0 {
        format!(
            "Nothing here is kept — every one is over {}. This cannot be undone.",
            human_size(keep_limit)
        )
    } else {
        format!(
            "{} cannot be put back: {}. Everything else is kept and can be \
             restored from the history (Ctrl+H).",
            counted_files(plan.unkeepable.len()),
            sample(&plan.unkeepable, 3)
        )
    };

    Confirm {
        title,
        detail,
        warning,
        // Nothing kept at all, or some of it not kept: either way something
        // here is going for good.
        alarming: keep_limit == 0 || !plan.fully_undoable(),
        confirm_label: if plan.len() == 1 {
            "Delete".to_owned()
        } else {
            format!("Delete {}", counted(files, dirs))
        },
    }
}

/// "3 files and 1 folder", with the halves that are zero left out.
#[must_use]
fn counted(files: usize, dirs: usize) -> String {
    match (files, dirs) {
        (0, 0) => "nothing".to_owned(),
        (f, 0) => counted_files(f),
        (0, d) => counted_dirs(d),
        (f, d) => format!("{} and {}", counted_files(f), counted_dirs(d)),
    }
}

fn counted_files(n: usize) -> String {
    if n == 1 {
        "1 file".to_owned()
    } else {
        format!("{n} files")
    }
}

fn counted_dirs(n: usize) -> String {
    if n == 1 {
        "1 folder".to_owned()
    } else {
        format!("{n} folders")
    }
}

/// Up to `max` names, then "and 4 more". Shared with the queue panel's
/// end-of-run report, so the two name files the same way.
fn sample(paths: &[String], max: usize) -> String {
    crate::browse_view::name_sample(paths, max)
}

/// Why a name will not do.
///
/// An enum rather than a bool, so the message the user reads is decided here
/// with the rule rather than beside the entry box where it would be written
/// twice and worded differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadName {
    Empty,
    /// Contains a `/`. A "rename" that moves a file to another directory is a
    /// different operation with different consequences, and the entry box that
    /// says "Name" must not be able to perform it by accident.
    HasSlash,
    /// `.` or `..`, which name a directory rather than a thing in it.
    Dots,
    /// A leading or trailing space, or a trailing dot. Legal on Linux and a
    /// trap: `report.txt ` and `report.txt` look identical in every list.
    Confusable,
    /// Already what it is called. Not an error the user has made, but not an
    /// operation either.
    Unchanged,
}

impl BadName {
    /// What to show under the entry box.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            BadName::Empty => "A name cannot be empty.",
            BadName::HasSlash => {
                "A name cannot contain \"/\". To move something, drag it or use F5."
            }
            BadName::Dots => "\".\" and \"..\" are directories, not names.",
            BadName::Confusable => {
                "Leading or trailing spaces make a name that looks like another one."
            }
            BadName::Unchanged => "That is already its name.",
        }
    }
}

/// Whether `name` can be used, given what the thing is called now.
///
/// `current` is empty when there is nothing to compare against — creating a
/// folder rather than renaming one.
///
/// # Errors
/// One [`BadName`] per reason, checked in the order a person would notice them.
pub fn check_name(name: &str, current: &str) -> Result<(), BadName> {
    if name.is_empty() {
        return Err(BadName::Empty);
    }
    if name.contains('/') {
        return Err(BadName::HasSlash);
    }
    if name == "." || name == ".." {
        return Err(BadName::Dots);
    }
    if name.trim() != name || name.ends_with('.') {
        return Err(BadName::Confusable);
    }
    if !current.is_empty() && name == current {
        return Err(BadName::Unchanged);
    }
    Ok(())
}

/// Where a rename of `path` to `name` lands.
///
/// The directory comes from `path` rather than from anywhere else, which is
/// what makes "a rename never moves anything" true by construction instead of
/// by [`check_name`] alone.
#[must_use]
pub fn rename_target(path: &str, name: &str) -> String {
    match parent_of(path) {
        Some(dir) => crate::browse_view::child_of(&dir, name),
        None => format!("/{name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cannot_add_lines_to_the_confirmation() {
        // The name is the server's. A newline in it used to put a fake line
        // in the title of the dialog that says what is about to be deleted.
        let plan = DeletePlan {
            files: vec!["/srv/x.txt\n\nFrom your Trash.".to_owned()],
            ..DeletePlan::default()
        };
        let c = confirm(&plan, "prod", 1 << 20);
        assert!(!c.title.contains('\n'), "{:?}", c.title);
        assert!(
            c.title.contains("\\n"),
            "the newline is shown, not hidden: {:?}",
            c.title
        );
    }

    #[test]
    fn a_direction_override_is_shown_not_obeyed() {
        assert_eq!(
            crate::browse_view::printable("photo\u{202e}gpj.exe"),
            "photo\\u{202e}gpj.exe"
        );
        assert_eq!(
            crate::browse_view::printable("r\u{e9}sum\u{e9} 日本"),
            "r\u{e9}sum\u{e9} 日本"
        );
    }

    const MB: u64 = 1024 * 1024;
    /// The shipped default, so the wording is exercised against a real number.
    const LIMIT: u64 = 256 * MB;

    fn f(rel: &str, len: u64) -> Found {
        Found::file(rel).sized(len)
    }

    // ---- the plan -----------------------------------------------------------

    #[test]
    fn a_directory_comes_apart_deepest_first() {
        // The order is the safety argument: a server refuses to remove a
        // directory with anything in it, so removing the deepest first makes
        // that refusal a check on the plan. Any other order and the refusal
        // fires on a plan that was right, or does not fire on one that was not.
        let plan = delete_plan(
            "/srv/www",
            &[
                Found::dir("site"),
                Found::dir("site/assets"),
                Found::dir("site/assets/img"),
                f("site/index.html", 90),
                f("site/assets/img/logo.png", 400),
            ],
            LIMIT,
        );

        assert_eq!(
            plan.dirs,
            [
                "/srv/www/site/assets/img",
                "/srv/www/site/assets",
                "/srv/www/site",
            ],
            "children before their parents"
        );
        assert_eq!(plan.files.len(), 2);
        assert_eq!(plan.bytes, 490);
        assert_eq!(plan.len(), 5, "every directory is its own removal");
    }

    #[test]
    fn an_empty_directory_is_still_removed() {
        // The mirror of the transfer rule that empty directories are created.
        // Deleting a folder and finding it still there is the same quiet kind
        // of wrong as copying one and getting a different one back.
        let plan = delete_plan("/srv", &[Found::dir("old")], LIMIT);
        assert_eq!(plan.dirs, ["/srv/old"]);
        assert!(plan.files.is_empty());
        assert!(!plan.is_empty());
    }

    #[test]
    fn nothing_escapes_the_directory_the_user_was_looking_at() {
        // A walker that returned `../etc/passwd` would otherwise delete outside
        // the folder the selection came from.
        let plan = delete_plan(
            "/srv/www",
            &[
                f("../../etc/passwd", 10),
                f("./sneaky", 10),
                f("/etc/shadow", 10),
                f("", 10),
                f("keep.txt", 10),
            ],
            LIMIT,
        );
        assert_eq!(plan.files, ["/srv/www/keep.txt"]);
    }

    #[test]
    fn the_files_too_large_to_keep_are_named_not_just_counted() {
        // A warning that says "3 files cannot be undone" leaves the user
        // guessing which; naming them is what makes it a decision rather than
        // a dread.
        let plan = delete_plan(
            "/srv",
            &[
                f("app.js", 4 * 1024),
                f("dump.sql", 900 * MB),
                f("video.mp4", 700 * MB),
            ],
            LIMIT,
        );
        assert_eq!(plan.unkeepable, ["/srv/dump.sql", "/srv/video.mp4"]);
        assert!(!plan.fully_undoable());
        assert_eq!(plan.files.len(), 3, "they are still deleted");
    }

    #[test]
    fn a_file_exactly_at_the_limit_is_still_kept() {
        // The same boundary the snapshot store draws, drawn the same way. Two
        // modules disagreeing about `>` versus `>=` would mean a dialog that
        // promises a copy the store then declines to make.
        let plan = delete_plan("/srv", &[f("edge.bin", LIMIT)], LIMIT);
        assert!(plan.unkeepable.is_empty());

        let over = delete_plan("/srv", &[f("edge.bin", LIMIT + 1)], LIMIT);
        assert_eq!(over.unkeepable.len(), 1);
    }

    // ---- what the dialog says ----------------------------------------------

    #[test]
    fn one_file_is_named_rather_than_counted() {
        let plan = delete_plan("/srv/www", &[f("index.html", 90)], LIMIT);
        let c = confirm(&plan, "/srv/www", LIMIT);
        assert_eq!(c.title, "Delete index.html?");
        assert_eq!(c.confirm_label, "Delete");
    }

    #[test]
    fn the_button_reads_back_what_it_will_do() {
        // The last thing read before an irreversible act. "Delete" over a
        // selection of forty is a button that does not say what it is about to
        // cost.
        let plan = delete_plan(
            "/srv",
            &[f("a", 1), f("b", 1), Found::dir("c"), f("c/d", 1)],
            LIMIT,
        );
        assert_eq!(c_label(&plan), "Delete 3 files and 1 folder");

        let just_files = delete_plan("/srv", &[f("a", 1), f("b", 1)], LIMIT);
        assert_eq!(c_label(&just_files), "Delete 2 files");

        // One thing is named in the title, so the button does not repeat the
        // count back — "Delete 1 file" under a heading that already says which
        // file is ceremony.
        let one_folder = delete_plan("/srv", &[Found::dir("c")], LIMIT);
        assert_eq!(c_label(&one_folder), "Delete");
        assert_eq!(
            confirm(&one_folder, "/srv", LIMIT).title,
            "Delete c?",
            "the title carries the name instead"
        );

        let two_folders = delete_plan("/srv", &[Found::dir("c"), Found::dir("d")], LIMIT);
        assert_eq!(c_label(&two_folders), "Delete 2 folders");
    }

    fn c_label(plan: &DeletePlan) -> String {
        confirm(plan, "/srv", LIMIT).confirm_label
    }

    #[test]
    fn the_promise_of_a_kept_copy_is_only_made_when_it_is_true() {
        // This sentence is a promise about someone's files. The conflict
        // dialog's equivalent went stale once and only a test noticed.
        let small = delete_plan("/srv", &[f("app.js", 4096)], LIMIT);
        let w = confirm(&small, "/srv", LIMIT).warning;
        assert!(w.contains("A copy is kept"), "{w}");
        assert!(w.contains("Ctrl+H"), "and says where to find it: {w}");

        let big = delete_plan("/srv", &[f("dump.sql", 900 * MB)], LIMIT);
        let w = confirm(&big, "/srv", LIMIT).warning;
        assert!(
            !w.contains("A copy is kept"),
            "nothing is kept, so it must not say so: {w}"
        );
        assert!(w.contains("cannot be undone"), "{w}");
    }

    #[test]
    fn a_mixed_selection_names_the_ones_that_will_not_come_back() {
        let plan = delete_plan("/srv", &[f("app.js", 4096), f("dump.sql", 900 * MB)], LIMIT);
        let w = confirm(&plan, "/srv", LIMIT).warning;
        assert!(w.contains("1 file cannot be put back"), "{w}");
        assert!(w.contains("dump.sql"), "named, not counted: {w}");
        assert!(
            w.contains("Everything else is kept"),
            "and the rest is still promised: {w}"
        );
    }

    #[test]
    fn keeping_turned_off_is_quoted_back_as_their_own_setting() {
        // "This cannot be undone" reads as a property of the app. It is not —
        // they turned it off, and the sentence should say where.
        let plan = delete_plan("/srv", &[f("app.js", 4096)], 0);
        let w = confirm(&plan, "/srv", 0).warning;
        assert!(w.contains("set to keep nothing"), "{w}");
        assert!(w.contains("Ctrl+,"), "and where to change it: {w}");
    }

    #[test]
    fn the_detail_says_where_from_because_two_panes_look_alike() {
        let plan = delete_plan("/srv/www", &[f("a", 1), f("b", 1)], LIMIT);
        let c = confirm(&plan, "/srv/www", LIMIT);
        assert!(c.detail.contains("/srv/www"), "{}", c.detail);
        assert!(c.detail.contains("2 files"), "{}", c.detail);
    }

    #[test]
    fn the_alarm_appears_exactly_when_something_is_lost_for_good() {
        // The design spends `danger` on three things and says a fourth
        // would stop it meaning anything. A delete earns it when it cannot be
        // put back — the same class of fact as the other three — and not when
        // it can.
        let keepable = delete_plan("/srv", &[f("app.js", 4096)], LIMIT);
        assert!(
            !confirm(&keepable, "/srv", LIMIT).alarming,
            "a delete that can be undone is an ordinary question"
        );

        let too_big = delete_plan("/srv", &[f("dump.sql", 900 * MB)], LIMIT);
        assert!(confirm(&too_big, "/srv", LIMIT).alarming);

        // Keeping turned off: nothing is recoverable, even though no single
        // file is over any limit.
        let nothing_kept = delete_plan("/srv", &[f("app.js", 4096)], 0);
        assert!(confirm(&nothing_kept, "/srv", 0).alarming);

        // An empty folder loses nothing, so it does not raise the alarm.
        let empty_dir = delete_plan("/srv", &[Found::dir("old")], LIMIT);
        assert!(!confirm(&empty_dir, "/srv", LIMIT).alarming);
    }

    // ---- names --------------------------------------------------------------

    #[test]
    fn a_name_cannot_be_a_path() {
        // The entry box says "Name". If a `/` were allowed it would silently be
        // a move, which is a different operation with different consequences —
        // and one nothing on that screen warned about.
        assert_eq!(check_name("../etc/passwd", ""), Err(BadName::HasSlash));
        assert_eq!(check_name("sub/file", ""), Err(BadName::HasSlash));
        assert_eq!(check_name("/absolute", ""), Err(BadName::HasSlash));
    }

    #[test]
    fn the_names_that_are_not_names_are_refused() {
        assert_eq!(check_name("", ""), Err(BadName::Empty));
        assert_eq!(check_name(".", ""), Err(BadName::Dots));
        assert_eq!(check_name("..", ""), Err(BadName::Dots));
    }

    #[test]
    fn a_name_that_looks_like_another_name_is_refused() {
        // Legal on Linux, and a trap: in a list of four hundred rows
        // `report.txt ` and `report.txt` are the same picture.
        assert_eq!(check_name(" report.txt", ""), Err(BadName::Confusable));
        assert_eq!(check_name("report.txt ", ""), Err(BadName::Confusable));
        assert_eq!(check_name("report.", ""), Err(BadName::Confusable));
        // A dotfile is a real name, not a trap.
        assert_eq!(check_name(".bashrc", ""), Ok(()));
    }

    #[test]
    fn renaming_something_to_what_it_is_called_is_not_an_operation() {
        assert_eq!(check_name("app.js", "app.js"), Err(BadName::Unchanged));
        assert_eq!(check_name("app.js", ""), Ok(()), "but creating one is");
        assert_eq!(check_name("main.js", "app.js"), Ok(()));
    }

    #[test]
    fn a_rename_lands_beside_what_it_renamed() {
        // The directory comes from the path, never from the entry box, which is
        // what makes "a rename never moves anything" true by construction.
        assert_eq!(
            rename_target("/srv/www/app.js", "main.js"),
            "/srv/www/main.js"
        );
        assert_eq!(rename_target("/app.js", "main.js"), "/main.js");
        assert_eq!(rename_target("app.js", "main.js"), "/main.js");
    }

    #[test]
    fn every_reason_a_name_is_refused_has_something_to_show_the_user() {
        // A validation that fails with no message is an entry box that will not
        // accept anything and will not say why.
        for bad in [
            BadName::Empty,
            BadName::HasSlash,
            BadName::Dots,
            BadName::Confusable,
            BadName::Unchanged,
        ] {
            assert!(!bad.message().is_empty(), "{bad:?} has nothing to say");
        }
    }
}
