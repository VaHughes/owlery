// SPDX-License-Identifier: GPL-3.0-or-later

//! What Owlery did, as a list a person can read.
//!
//! The journal is the record; this is the view of it. Same seam as everywhere
//! else in this crate: what a row says, and whether it offers to put something
//! back, is decided here and tested with no display.
//!
//! This could eventually be a timeline with diffs, and a
//! "review what your AI agent did on the server" screen is the same data
//! again. This is the first, plain version of it: what happened, when, and
//! whether it can be reversed.

use owlery_daemon::service::OperationView;

use crate::browse_view::{self, human_size};

/// One line of history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: u64,
    /// The file, as the user would name it.
    pub title: String,
    /// Where it went, how big, and how long ago.
    pub detail: String,
    /// Whether a previous version is still kept.
    pub undoable: bool,
    /// True for a failure, which reads differently from a success.
    pub failed: bool,
}

impl Row {
    /// Build the row for `op`, relative to `now` in unix seconds.
    ///
    /// `now` is passed in rather than read from the clock so the wording can be
    /// tested at all — a function that asks the system what time it is cannot be
    /// asserted against.
    #[must_use]
    pub fn of(op: &OperationView, now: u64) -> Row {
        let failed = op.state == "failed";

        let detail = if failed {
            // The reason is the only thing worth the width. Paths are still in
            // the journal; the reason is what the user is looking for.
            format!("{} · {}", ago(op.at, now), op.detail)
        } else {
            // Every kind says what it did and to what. A transfer keeps its
            // arrow because two paths need one; the rest have a single path and
            // an arrow on them would be drawing a direction nothing went in.
            let what = match op.kind.as_str() {
                "upload" => format!("{} → {}", human_size(op.bytes), op.path),
                "download" => format!("{} ← {}", human_size(op.bytes), op.path),
                // The size is worth saying on a delete for the same reason it
                // is on a transfer, and for one more: it is the number that
                // decides whether a copy was kept.
                "delete" => format!("deleted {} · {}", human_size(op.bytes), op.path),
                // Both ends, because a move is the one operation where "where
                // it was" is the thing the user is looking for — it is not
                // there any more.
                "move" => format!("{} · {} ⇒ {}", human_size(op.bytes), op.from, op.path),
                "remove folder" => format!("removed the folder {}", op.path),
                "rename" => format!(
                    "{} → {}",
                    browse_view::basename(&op.from),
                    browse_view::basename(&op.path)
                ),
                "new folder" => format!("created the folder {}", op.path),
                // A kind this build does not know about is still history. Say
                // what it was rather than dropping the row: a version of the
                // window older than the daemon must not silently hide
                // operations someone is looking for.
                other => format!("{other} · {}", op.path),
            };
            format!("{} · {what}", ago(op.at, now))
        };

        Row {
            id: op.id,
            title: if failed && op.can_restore() {
                format!(
                    "{} · {}",
                    browse_view::printable(&op.host),
                    browse_view::printable(&op.path)
                )
            } else {
                browse_view::basename(&op.path)
            },
            detail,
            // An unconfirmed request can have a recoverable original.
            undoable: op.can_restore(),
            failed,
        }
    }
}

/// How long ago, in words.
///
/// Coarse on purpose. A history list is scanned, not studied: "3 minutes ago"
/// is what someone needs to recognise the thing they just did, and a timestamp
/// to the second is a number to decode.
#[must_use]
pub fn ago(then: u64, now: u64) -> String {
    // A clock that went backwards — an NTP step, a suspended laptop — must not
    // produce "18446744073709 seconds ago".
    let seconds = now.saturating_sub(then);
    match seconds {
        0..=9 => "just now".to_owned(),
        10..=59 => format!("{seconds} seconds ago"),
        60..=5399 => {
            let m = seconds / 60;
            format!("{m} minute{} ago", plural(m))
        }
        // Up to a full day in hours. Ending this arm at 21.99 hours left a
        // two-hour hole where `seconds / 86_400` is still 0 and everything read
        // "0 days ago" — the boundary test asserted 79_199 and stopped one
        // second short of the bug.
        5400..=86_399 => {
            let h = seconds / 3600;
            format!("{h} hour{} ago", plural(h))
        }
        _ => {
            let d = seconds / 86_400;
            format!("{d} day{} ago", plural(d))
        }
    }
}

const fn plural(n: u64) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// The line shown when there is no history yet.
#[must_use]
pub fn empty_note() -> String {
    "Nothing yet. Every transfer is recorded here, and anything it replaced can be put \
     back."
        .to_owned()
}

pub fn remote_copy_summary(plan: &owlery_daemon::remote_copy::Plan) -> String {
    let mut result = format!(
        "{}:{} → {}:{}\n\n",
        plan.request.source_host,
        plan.request.source_root,
        plan.request.destination_host,
        plan.request.destination_root
    );
    for step in &plan.steps {
        result.push_str(&format!(
            "{} {}{}\n",
            if step.directory {
                "Folder"
            } else if step.expected == owlery_daemon::automation::EXPECT_ABSENT {
                "Add"
            } else {
                "Replace"
            },
            step.path,
            if step.directory {
                String::new()
            } else {
                format!(" · {} byte{}", step.bytes, plural(step.bytes))
            }
        ));
    }
    result
}

pub fn agent_event(entry: &owlery_daemon::bridge::AuditEntry, now: u64) -> String {
    let event = match entry.event.as_str() {
        "requested" => "Awaiting approval",
        "approved" => "Approved",
        "denied" => "Denied",
        "revoked" => "Access revoked",
        "expired" => "Approval expired",
        "completed" => "Command completed",
        "failed" => "Command failed",
        "transfer_finished" => "Transfer outcome",
        other => other,
    };
    format!(
        "{} · {} · profile {}\nSession {} · request {}\n{}\n{}{}",
        ago(entry.timestamp, now),
        event,
        entry.profile,
        entry.session,
        entry.id,
        serde_json::to_string(&entry.command).unwrap_or_default(),
        entry.message,
        if entry.jobs.is_empty() {
            String::new()
        } else {
            format!(
                "\nQueue jobs: {}",
                entry
                    .jobs
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    )
}

pub fn agent_job_states(ids: &[u64], jobs: &[owlery_daemon::service::JobView]) -> String {
    ids.iter().map(|id| match jobs.iter().find(|j| j.id == *id) {
        Some(job) => format!("\nJob {id}: {}{}", job.state, if job.detail.is_empty() { String::new() } else { format!(" · {}", job.detail) }),
        None => format!("\nJob {id}: no longer in the queue; review the transfer outcome in history or later audit events."),
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn agent_review_keeps_exact_command_attribution_and_never_calls_missing_jobs_done() {
        let entry = owlery_daemon::bridge::AuditEntry {
            id: "request-1".into(),
            session: "session-1".into(),
            profile: "Production".into(),
            command: owlery_daemon::commands::Command::List {
                profile: "Production".into(),
                path: "/srv/site".into(),
            },
            timestamp: 100,
            event: "completed".into(),
            message: "Queued".into(),
            jobs: vec![7],
        };
        let text = agent_event(&entry, 100);
        assert!(text.starts_with("just now · Command completed · profile Production"));
        assert!(text.contains("Session session-1 · request request-1"));
        assert!(text.contains("\"path\":\"/srv/site\""));
        let status = agent_job_states(&[7], &[]);
        assert!(status.contains("no longer in the queue"));
        assert!(!status.contains("done"));
        let mut queue = owlery_daemon::queue::Queue::new();
        let id = queue.enqueue(
            owlery_daemon::queue::Direction::Upload,
            "site".into(),
            "/tmp/source".into(),
            "/srv/target".into(),
        );
        queue.give_up(id, "destination changed".into());
        let job = owlery_daemon::service::JobView::from(queue.get(id).unwrap());
        let status = agent_job_states(&[id], &[job]);
        assert!(status.contains("failed"));
        assert!(status.contains("destination changed"));
    }
    #[test]
    fn remote_copy_review_distinguishes_additions_replacements_and_directories() {
        use owlery_daemon::remote_copy::{Plan, Request, Step};
        let step = |path: &str, directory: bool, expected: &str| Step {
            path: path.into(),
            directory,
            bytes: 3,
            expected: expected.into(),
            source_digest: String::new(),
            job: None,
        };
        let plan = Plan {
            id: "copy-a".into(),
            request: Request {
                source_host: "first".into(),
                source_root: "/source".into(),
                destination_host: "second".into(),
                destination_root: "/target".into(),
                paths: vec!["tree".into()],
                replace: true,
            },
            steps: vec![
                step("tree", true, ""),
                step("tree/add", false, owlery_daemon::automation::EXPECT_ABSENT),
                step("tree/replace", false, "digest"),
            ],
            next: 0,
            status: "Awaiting review".into(),
        };
        let text = remote_copy_summary(&plan);
        assert!(text.contains("first:/source → second:/target"));
        assert!(text.contains("Folder tree"));
        assert!(text.contains("Add tree/add"));
        assert!(text.contains("Replace tree/replace"));
    }

    fn op(direction: &str, state: &str, at: u64, undoable: bool) -> OperationView {
        let path = if direction == "upload" {
            "/srv/www/index.html"
        } else {
            "/home/u/site/index.html"
        };
        OperationView {
            id: 7,
            at,
            kind: direction.to_owned(),
            direction: direction.to_owned(),
            host: "prod".to_owned(),
            path: path.to_owned(),
            from: String::new(),
            bytes: 4096,
            state: state.to_owned(),
            detail: String::new(),
            undoable,
        }
    }

    /// An operation that is not a transfer.
    fn other(kind: &str, path: &str, from: &str) -> OperationView {
        OperationView {
            id: 7,
            at: 100,
            kind: kind.to_owned(),
            direction: String::new(),
            host: "prod".to_owned(),
            path: path.to_owned(),
            from: from.to_owned(),
            bytes: 4096,
            state: "done".to_owned(),
            detail: String::new(),
            undoable: true,
        }
    }

    // ---- how long ago -------------------------------------------------------

    #[test]
    fn recent_things_are_just_now_rather_than_a_number() {
        // A history list is scanned, not studied. "4 seconds ago" is a number
        // to decode where "just now" is a fact.
        assert_eq!(ago(100, 100), "just now");
        assert_eq!(ago(100, 109), "just now");
        assert_eq!(ago(100, 110), "10 seconds ago");
    }

    #[test]
    fn the_units_change_before_the_number_gets_silly() {
        assert_eq!(ago(0, 60), "1 minute ago");
        assert_eq!(ago(0, 120), "2 minutes ago");
        // 89 minutes reads worse than "1 hour", so the switch is before 90.
        assert_eq!(ago(0, 5399), "89 minutes ago");
        assert_eq!(ago(0, 5400), "1 hour ago");
        assert_eq!(ago(0, 79_199), "21 hours ago");
        // The gap that existed here: hours stopped at 21.99 while days divides
        // by 86_400, so everything in between read "0 days ago".
        assert_eq!(ago(0, 79_200), "22 hours ago");
        assert_eq!(ago(0, 86_399), "23 hours ago");
        assert_eq!(ago(0, 86_400), "1 day ago");
        assert_eq!(ago(0, 86_400 * 3), "3 days ago");
        // Nothing anywhere should ever read as zero of anything.
        for s in (0..(86_400 * 3)).step_by(997) {
            let said = ago(0, s);
            assert!(!said.starts_with("0 "), "{s}s reads as {said}");
        }
    }

    #[test]
    fn a_clock_that_went_backwards_does_not_produce_nonsense() {
        // An NTP step or a suspended laptop can put `then` in the future, and
        // an unsaturated subtraction there reads "18446744073709 seconds ago".
        assert_eq!(ago(500, 100), "just now");
    }

    // ---- what a row says ----------------------------------------------------

    #[test]
    fn an_upload_names_where_it_went_on_the_server() {
        let row = Row::of(&op("upload", "done", 0, true), 60);
        assert_eq!(row.title, "index.html");
        assert!(row.detail.contains('→'), "{}", row.detail);
        assert!(row.detail.contains("/srv/www/index.html"));
        assert!(row.detail.contains("4.0 KB"));
        assert!(row.detail.starts_with("1 minute ago"));
    }

    #[test]
    fn a_download_names_where_it_went_on_this_machine() {
        let row = Row::of(&op("download", "done", 0, false), 60);
        assert!(row.detail.contains('←'));
        assert!(row.detail.contains("/home/u/site/index.html"));
    }

    #[test]
    fn a_delete_says_so_and_says_how_big_it_was() {
        // The size is not decoration on this row: it is the number that decided
        // whether a copy was kept, which is the same number that decides
        // whether the undo on this line will work.
        let row = Row::of(&other("delete", "/srv/www/app.js", ""), 100);
        assert_eq!(row.title, "app.js");
        assert!(row.detail.contains("deleted"), "{}", row.detail);
        assert!(row.detail.contains("4.0 KB"), "{}", row.detail);
        assert!(row.detail.contains("/srv/www/app.js"));
        assert!(
            !row.detail.contains('→') && !row.detail.contains('←'),
            "nothing went anywhere, so no arrow: {}",
            row.detail
        );
    }

    #[test]
    fn a_rename_shows_both_names_because_one_of_them_is_the_point() {
        let row = Row::of(
            &other("rename", "/srv/www/index.html", "/srv/www/old.html"),
            100,
        );
        assert_eq!(row.title, "index.html", "titled with the name it has now");
        assert!(row.detail.contains("old.html"), "{}", row.detail);
        assert!(row.detail.contains("index.html"), "{}", row.detail);
    }

    #[test]
    fn a_move_shows_both_ends_because_the_file_is_no_longer_where_it_was() {
        // The one operation where the *source* is what the user is hunting
        // for: they are looking at this line precisely because the file is not
        // where they left it.
        let row = Row::of(
            &other("move", "/srv/www/app.js", "/home/u/dist/app.js"),
            100,
        );
        assert_eq!(row.title, "app.js");
        assert!(row.detail.contains("/home/u/dist/app.js"), "{}", row.detail);
        assert!(row.detail.contains("/srv/www/app.js"), "{}", row.detail);
        assert!(row.detail.contains("4.0 KB"), "{}", row.detail);
    }

    #[test]
    fn the_folder_operations_read_as_sentences() {
        let made = Row::of(&other("new folder", "/srv/www/v2", ""), 100);
        assert!(
            made.detail.contains("created the folder"),
            "{}",
            made.detail
        );

        let gone = Row::of(&other("remove folder", "/srv/www/v1", ""), 100);
        assert!(
            gone.detail.contains("removed the folder"),
            "{}",
            gone.detail
        );
    }

    #[test]
    fn a_kind_this_build_does_not_know_is_still_shown() {
        // The daemon and the window are separate processes on separate release
        // schedules. Dropping the row, or rendering it as an empty line, would
        // hide an operation from the one screen that exists to account for
        // every operation.
        let row = Row::of(&other("chmod", "/srv/www/app.js", ""), 100);
        assert_eq!(row.title, "app.js");
        assert!(row.detail.contains("chmod"), "{}", row.detail);
        assert!(row.detail.contains("/srv/www/app.js"), "{}", row.detail);
    }

    #[test]
    fn a_failure_spends_the_row_on_the_reason() {
        // The paths are still in the journal. The reason is what the user came
        // to the history to find.
        let mut o = op("upload", "failed", 0, false);
        o.detail = "could not connect to prod: no route to host".to_owned();
        let row = Row::of(&o, 30);
        assert!(row.detail.contains("no route to host"), "{}", row.detail);
        assert!(row.failed);
    }

    #[test]
    fn an_ordinary_failure_never_offers_to_be_undone() {
        // It changed nothing, so there is nothing to put back — and offering it
        // would mean writing a file the user never asked to change. The daemon
        // refuses too; this is belt to that brace.
        let mut o = op("upload", "failed", 0, true);
        o.detail = "connection reset".to_owned();
        assert!(!Row::of(&o, 10).undoable);
    }

    #[test]
    fn a_lost_reply_still_offers_recovery_when_the_daemon_kept_the_original() {
        let mut o = op("upload", "failed", 0, true);
        o.detail = "Review required. The server did not confirm the upload.".into();
        let row = Row::of(&o, 10);
        assert!(row.failed && row.undoable);
    }

    #[test]
    fn only_an_operation_with_a_kept_version_offers_undo() {
        assert!(Row::of(&op("upload", "done", 0, true), 10).undoable);
        assert!(!Row::of(&op("upload", "done", 0, false), 10).undoable);
    }

    #[test]
    fn the_empty_note_explains_what_this_list_is_for() {
        // An empty panel with no words is a panel that looks broken.
        let note = empty_note();
        assert!(note.contains("recorded"));
        assert!(note.contains("put back"));
    }
}
