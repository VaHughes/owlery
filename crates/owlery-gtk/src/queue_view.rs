// SPDX-License-Identifier: GPL-3.0-or-later

//! The queue panel, as data.
//!
//! Third module on the same seam as [`crate::hostkey_view`] and
//! [`crate::browse_view`]: what a job's row says is decided here and tested with
//! no display, no bus and no daemon.
//!
//! The input is [`JobView`], which crosses D-Bus and is therefore a
//! *compatibility boundary*, not an internal type. Its `state` is a string and
//! its `bytes_total` is `0` when unknown, both because D-Bus has no better way
//! to say either. This module is where those wire compromises are turned back
//! into something a UI can rely on — including the case the daemon's own docs
//! warn about, a total of zero, which must never be read as "complete".

use std::collections::HashSet;
use std::time::Duration;

use owlery_daemon::service::JobView;

use crate::browse_view::{self, human_size};

/// Where a job is. Mirrors the daemon's `JobState`, reconstructed from the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Queued,
    Running,
    Finishing,
    Paused,
    Done,
    Failed,
    Review,
    /// A state this build does not know. Kept rather than collapsed into
    /// something familiar: the daemon may be newer than the window (they are
    /// separate processes and are updated separately), and guessing that an
    /// unrecognised state means "done" is how a UI reports success for something
    /// that did not happen.
    Unknown(String),
}

impl State {
    #[must_use]
    pub fn from_wire(s: &str) -> State {
        match s {
            "queued" => State::Queued,
            "running" => State::Running,
            "paused" => State::Paused,
            "done" => State::Done,
            "failed" => State::Failed,
            other => State::Unknown(other.to_owned()),
        }
    }

    /// The style class for the row. Only failure gets a colour of its own.
    #[must_use]
    pub fn css_class(&self) -> &'static str {
        match self {
            State::Failed | State::Review => "job-failed",
            State::Done => "job-done",
            State::Running | State::Finishing => "job-running",
            // Queued, paused and anything unrecognised look the same: waiting,
            // and not claiming to be anything more definite than that.
            _ => "job-waiting",
        }
    }

    /// Whether this job still has work ahead of it.
    #[must_use]
    pub const fn is_finished(&self) -> bool {
        matches!(self, State::Done | State::Failed | State::Review)
    }

    /// Cancel all leaves final requests and notices needing review alone.
    #[must_use]
    pub fn is_cancellable(&self) -> bool {
        !matches!(self, State::Done | State::Finishing | State::Review)
    }

    /// A notice requiring review can be dismissed individually.
    #[must_use]
    pub fn can_remove(&self) -> bool {
        self.is_cancellable() || *self == State::Review
    }
}

/// One row of the panel.
#[derive(Debug, Clone, PartialEq)]
pub struct JobRow {
    pub id: u64,
    /// The file's name — what the user recognises. Never the whole path, which
    /// is in `detail`.
    pub title: String,
    pub detail: String,
    /// `0.0..=1.0`, or `None` when the total is unknown and a bar would be a
    /// guess. See [`JobRow::of`].
    pub progress: Option<f64>,
    pub state: State,
    /// Which way the bytes are going, for a progress widget that says so.
    /// `false` for an operation that moves none — a delete has one path and no
    /// direction, and the same reasoning as `arrow` applies.
    pub outbound: bool,
}

impl JobRow {
    #[must_use]
    pub fn of(job: &JobView) -> JobRow {
        let state = if job.needs_review() {
            State::Review
        } else if job.finishing() {
            State::Finishing
        } else {
            State::from_wire(&job.state)
        };
        // `target` is the daemon's answer to "which path is this job about",
        // computed once there so a row and a log line cannot disagree. The
        // window used to re-derive it from the direction, which was one more
        // place for the two sides to drift apart.
        let title = if state == State::Review {
            // A background job may belong to another tab or server.
            let path = if job.remote.is_empty() {
                &job.local
            } else {
                &job.remote
            };
            format!(
                "{} · {}",
                browse_view::printable(&job.host),
                browse_view::printable(path)
            )
        } else {
            browse_view::basename(&job.target)
        };

        // Only a transfer gets an arrow. A delete has one path and no
        // direction, and pointing at the host would be saying something went
        // that way when nothing did.
        let arrow = match job.direction.as_str() {
            "upload" => "→",
            "download" => "←",
            _ => "·",
        };
        let moves_bytes = !job.direction.is_empty();
        let detail = match &state {
            // A failure's reason is the only thing worth the row's width; the
            // paths are still recoverable from the daemon, the reason is not.
            //
            // Whether it is coming back is worth the words though: a red row the
            // daemon is two seconds from retrying looks exactly like one it has
            // given up on, so a user watching a flaky connection sees a wall of
            // failures and starts pressing Retry on jobs that were already
            // fixing themselves.
            State::Failed if job.will_retry => format!("{} — trying again", job.detail),
            State::Failed | State::Review => job.detail.clone(),
            State::Finishing => format!("{} · {}", job.detail, job.host),
            // A job that moved no bytes has no size worth reporting; what it
            // did and where is the whole story.
            State::Done if !moves_bytes => format!("{} {arrow} {}", job.op, job.host),
            State::Done => format!("{} {arrow} {}", human_size(job.bytes_done), job.host),
            State::Running
                if job.op == "move" && job.bytes_total > 0 && job.bytes_done == job.bytes_total =>
            {
                format!("Verifying the move before removal {arrow} {}", job.host)
            }
            State::Running
                if moves_bytes && job.bytes_total > 0 && job.bytes_done == job.bytes_total =>
            {
                format!("Checking the transfer {arrow} {}", job.host)
            }
            _ if !moves_bytes => format!("{} {arrow} {}", job.op, job.host),
            _ => {
                let counts = match progress_of(job) {
                    Some(_) => format!(
                        "{} of {}",
                        human_size(job.bytes_done),
                        human_size(job.bytes_total)
                    ),
                    // No total: say the count we have rather than inventing a
                    // denominator. "3.1 MB so far" is honest; "3.1 MB of 0" is
                    // the bug the daemon's wire docs predict.
                    None => format!("{} so far", human_size(job.bytes_done)),
                };
                // Speed and time left join the row only once they are real, and
                // they arrive separately: a rate exists about a second into a
                // transfer, an ETA only once the size is also known. Appending
                // rather than reformatting means the line grows as the daemon
                // learns things instead of jumping between three layouts.
                let mut line = format!("{counts} {arrow} {}", job.host);
                if let Some(rate) = human_rate(job.bytes_per_second) {
                    line.push_str(" · ");
                    line.push_str(&rate);
                }
                if let Some(left) = eta_of(job) {
                    line.push_str(" · ");
                    line.push_str(&human_eta(left));
                }
                line
            }
        };

        JobRow {
            outbound: job.direction == "upload",
            id: job.id,
            title,
            detail,
            progress: progress_of(job),
            state,
        }
    }
}

/// Something the user can do to one job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobAction {
    Pause,
    Resume,
    /// Queue a failed job again, forgiving its attempt count.
    Retry,
    /// Remove the row and give up any private resume point.
    Cancel,
}

impl JobAction {
    #[must_use]
    pub const fn icon(self) -> &'static str {
        match self {
            JobAction::Pause => "media-playback-pause-symbolic",
            JobAction::Resume => "media-playback-start-symbolic",
            JobAction::Retry => "view-refresh-symbolic",
            JobAction::Cancel => "window-close-symbolic",
        }
    }

    #[must_use]
    pub const fn tooltip(self) -> &'static str {
        match self {
            JobAction::Pause => "Pause — the partial file is kept, so resuming carries on",
            JobAction::Resume => "Resume from where it stopped",
            JobAction::Retry => "Try again, starting the attempt count over",
            JobAction::Cancel => "Remove from the queue",
        }
    }
}

/// What a job in this state can be told to do.
///
/// A finished row can be cleared in bulk. A request already sent cannot
/// be recalled. Review rows can be dismissed but must never offer Retry.
#[must_use]
pub fn actions_for(state: &State) -> Vec<JobAction> {
    match state {
        // Queued as well as running: pausing before it starts is how you stop a
        // long queue from reaching a host you are about to take down.
        State::Queued | State::Running => vec![JobAction::Pause, JobAction::Cancel],
        State::Paused => vec![JobAction::Resume, JobAction::Cancel],
        State::Failed => vec![JobAction::Retry, JobAction::Cancel],
        // Nothing to do to a finished job but forget it, and "Clear finished"
        // does that for all of them at once.
        State::Done | State::Finishing => Vec::new(),
        State::Review | State::Unknown(_) => vec![JobAction::Cancel],
    }
}

/// The one thing Enter should do to a job in this state.
///
/// Always the non-destructive one: pause a running job, resume a paused one,
/// retry a failed one. Never Cancel, which has its own key — the primary key on
/// a list is pressed by reflex, and reflex must not be able to remove things.
#[must_use]
pub fn primary_action(state: &State) -> Option<JobAction> {
    actions_for(state)
        .into_iter()
        .find(|a| *a != JobAction::Cancel)
}

/// Where a finished job put its bytes.
///
/// A pane showing that directory is now out of date, and a file-transfer client
/// whose panes do not show the file it just transferred is telling the user the
/// transfer did not happen. Computed from the wire view rather than remembered
/// at enqueue time so a job that outlived a window restart still refreshes the
/// right pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    /// True when the change happened on the server.
    pub to_remote: bool,
    /// The directory that changed, never the file itself.
    pub dir: String,
}

/// Which pane a finished job changed, and where.
///
/// A transfer names both endpoints. A queued local folder removal
/// following a move names only its local path.
#[must_use]
pub fn destination(job: &JobView) -> Destination {
    let to_remote = job.direction != "download" && !job.remote.is_empty();
    let path = if to_remote { &job.remote } else { &job.local };
    Destination {
        to_remote,
        // `crate::browse_view::parent_of` and nothing else: both sides are POSIX
        // paths and the rule for "the directory this lives in" must not differ
        // between the panes.
        dir: crate::browse_view::parent_of(path).unwrap_or_else(|| "/".to_owned()),
    }
}

/// A burst of completed jobs needs at most one refresh per visible pane.
/// A move changes both ends. Local paths are shared across all tabs, while a
/// remote path is meaningful only on that tab's host.
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Refresh {
    pub local: bool,
    pub remote: bool,
}

pub(crate) fn changes(
    jobs: &[JobView],
    settled: &mut HashSet<u64>,
    host: &str,
    local: &str,
    remote: &str,
) -> Refresh {
    let mut refresh = Refresh::default();
    let mut done = HashSet::with_capacity(jobs.len());
    for job in jobs {
        // A move can fail after the destination was committed. Refresh
        // once when it settles so the user can see both copies.
        let stopped_move = job.op == "move" && job.state == "failed" && !job.will_retry;
        if job.state != "done" && !stopped_move && !job.needs_review() {
            continue;
        }
        done.insert(job.id);
        if settled.contains(&job.id) {
            continue;
        }
        let dest = destination(job);
        if dest.to_remote {
            refresh.remote |= host == job.host && dest.dir == remote;
        } else {
            refresh.local |= dest.dir == local;
        }
        if job.op == "move" {
            if dest.to_remote {
                refresh.local |= browse_view::parent_of(&job.local).as_deref() == Some(local);
            } else {
                refresh.remote |= host == job.host
                    && browse_view::parent_of(&job.remote).as_deref() == Some(remote);
            }
        }
    }
    *settled = done;
    refresh
}

/// The fraction complete, if it can be known.
///
/// `bytes_total == 0` means *unknown*, not empty: D-Bus has no option type and
/// the daemon documents zero as the absent case. Treating it as a denominator
/// gives either a division by zero or, worse, a full bar for a transfer that has
/// not started.
///
/// Clamped, because the total comes from a remote server. A file that grew since
/// it was sized would otherwise drive a progress bar past its own end.
fn progress_of(job: &JobView) -> Option<f64> {
    if job.bytes_total == 0 {
        return None;
    }
    Some((job.bytes_done as f64 / job.bytes_total as f64).clamp(0.0, 1.0))
}

/// A measured speed, as the panel says it.
///
/// `None` for the daemon's zero, which covers both "not running" and "not going
/// long enough to say" — see the field on `JobView`. A row that printed "0 B/s"
/// for a transfer in its first second would be reporting a stall that is not
/// happening, and the two cases are indistinguishable by the time they reach
/// here anyway.
///
/// Units come from [`human_size`] rather than a second scale of its own, so a
/// file's size and the speed it is moving at are never quoted in different
/// idioms on the same line.
#[must_use]
pub fn human_rate(bytes_per_second: u64) -> Option<String> {
    if bytes_per_second == 0 {
        return None;
    }
    Some(format!("{}/s", human_size(bytes_per_second)))
}

/// How long the rest of this job will take, if it carries on as it is.
///
/// `None` unless both halves are actually known: a rate, and a total to subtract
/// the done bytes from. The daemon does not learn a file's size until it asks,
/// so "unknown total" is a real and common state early in a job — and an ETA
/// invented for it would be the exact thing every user has learned to distrust
/// in every other client.
#[must_use]
pub fn eta_of(job: &JobView) -> Option<Duration> {
    if job.bytes_total == 0 || job.bytes_per_second == 0 {
        return None;
    }
    let remaining = job.bytes_total.saturating_sub(job.bytes_done);
    // Already there, or past it because the file grew since it was sized. Either
    // way there is no waiting left to describe.
    if remaining == 0 {
        return None;
    }
    // `try_`: a rate of one byte a second against an exabyte-sized total
    // overflowed `Duration` and `from_secs_f64` panicked, taking the window
    // with it. Past what a Duration holds there is no ETA worth showing.
    Duration::try_from_secs_f64(remaining as f64 / job.bytes_per_second as f64).ok()
}

/// An ETA in words, hedged on purpose.
///
/// Every one of these starts with "about", and the numbers get coarser as they
/// get bigger, because the estimate does too: it is the current speed projected
/// forward, and the further forward it is projected the less that speed is worth.
/// "about 2 min left" is a claim the transfer can keep; "1:47 left", counting
/// down a second at a time, is a promise that visibly breaks the moment the
/// network wobbles — which is the countdown everyone remembers being lied to by.
#[must_use]
pub fn human_eta(left: Duration) -> String {
    let secs = left.as_secs();
    if secs < 10 {
        // Below this the number changes faster than it can be read, and the
        // difference between four seconds and eight is not worth a digit.
        "a few seconds left".to_owned()
    } else if secs < 55 {
        // To the nearest ten: a one-second resolution on a projection made from
        // a five-second average is precision that is not there. The cut is at 55
        // rather than 60 so the last bucket cannot round up to "about 60 sec",
        // which is a minute said the long way.
        format!("about {} sec left", (secs + 5) / 10 * 10)
    } else if secs < 3540 {
        // Rounded up, so "about 1 min left" never means ninety seconds. Cut at
        // 59 minutes for the same reason the seconds bucket cuts at 55: the top
        // of the range should hand over rather than say the next unit the long
        // way round.
        format!("about {} min left", secs.div_ceil(60))
    } else {
        // Nearest hour rather than up. Past an hour the estimate is a current
        // speed projected across a span nothing can promise, and rounding 1h01m
        // up to "2 hr" would be reporting that uncertainty as if it were bad
        // news. At least one, because we are here.
        let hours = ((secs + 1800) / 3600).max(1);
        format!("about {hours} hr left")
    }
}

/// Whether this job still has something coming.
///
/// Not `!is_finished()`: a **failed** job may be between backoffs, on its way
/// back to `Queued` under the daemon's own retry. The daemon says which
/// (`will_retry`), because the retry policy is its own — and getting this wrong
/// in the quiet direction is the whole reason the end-of-run report can be
/// trusted. Announcing "3 failed" the moment a first attempt lost its
/// connection, while the daemon was two seconds from succeeding, would be a
/// summary that cries wolf, which is worse than the silence it replaced.
#[must_use]
pub fn still_to_come(job: &JobView) -> bool {
    match State::from_wire(&job.state) {
        State::Done => false,
        State::Failed => job.will_retry,
        // Paused counts: the run is not over, the user stopped it. And an
        // unrecognised state is assumed to be going somewhere, because the
        // alternative is declaring a run finished on the strength of a word this
        // build does not know.
        _ => true,
    }
}

/// What a run of the queue came to, once it has stopped.
///
/// "Carried on with the rest, told me about them" is the behaviour
/// user research records people praising, and only the first half of it
/// was true: a two-hundred-file upload with three failures finished in silence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub finished: usize,
    /// The jobs that will not be tried again, named. Paths, so the sentence can
    /// show basenames while the queue rows still carry the full story.
    pub failed: Vec<String>,
    pub review: Vec<String>,
}

impl Run {
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.failed.is_empty() && self.review.is_empty()
    }

    /// The one line the window says when the queue goes quiet.
    ///
    /// Leads with what worked and then names what did not, in that order,
    /// because that is the order the praised behaviour is described in — the
    /// reassurance is that the run *continued*, and the actionable part is
    /// which files to look at. Named rather than counted for the same reason
    /// the delete confirmation names files: "3 failed" is a number to agree
    /// with, `deploy.tar.gz` is a chance to notice.
    #[must_use]
    pub fn sentence(&self) -> String {
        /// Enough to recognise the run by, short enough for one status line.
        /// The failed rows are still in the panel with their reasons.
        const NAMED: usize = 3;

        let failed = self.failed.len();
        if !self.review.is_empty() {
            let names = browse_view::name_sample(&self.review, NAMED);
            let mut summary = Vec::new();
            if self.finished > 0 {
                summary.push(format!("{} finished", self.finished));
            }
            if failed > 0 {
                summary.push(format!("{failed} failed"));
            }
            summary.push(format!("Check both folders for {names}"));
            return summary.join(" · ");
        }
        if failed == 0 {
            return match self.finished {
                1 => "Finished.".to_owned(),
                n => format!("All {n} finished."),
            };
        }
        let names = browse_view::name_sample(&self.failed, NAMED);
        // "0 finished" is a real outcome — a host that was down for all of it —
        // and saying it that way reads as a broken counter rather than a run
        // where nothing worked.
        if self.finished == 0 {
            return format!("Nothing finished. {failed} failed: {names}");
        }
        format!("{} finished, {failed} failed: {names}", self.finished)
    }
}

/// What the run came to, or `None` while it is still going.
///
/// `None` for an empty queue too: nothing ran, so there is nothing to report,
/// and "Clear finished" must not read as a run that just ended.
#[must_use]
pub fn finished_run(jobs: &[JobView]) -> Option<Run> {
    if jobs.is_empty() || jobs.iter().any(still_to_come) {
        return None;
    }
    Some(Run {
        finished: jobs
            .iter()
            .filter(|j| State::from_wire(&j.state) == State::Done)
            .count(),
        failed: jobs
            .iter()
            .filter(|j| State::from_wire(&j.state) == State::Failed && !j.needs_review())
            .map(|j| j.target.clone())
            .collect(),
        review: jobs
            .iter()
            .filter(|j| j.needs_review())
            .map(|j| j.target.clone())
            .collect(),
    })
}

/// The whole panel.
#[derive(Debug, Clone, PartialEq)]
pub struct Panel {
    pub rows: Vec<JobRow>,
    /// One line for when the panel is collapsed or the rows are off-screen.
    pub summary: String,
    /// What the connection is doing right now, summed over everything running —
    /// `None` when nothing is moving, which is not the same as zero and must not
    /// be drawn as it.
    ///
    /// A sum rather than "the rate of the one running job" because the engine
    /// running one transfer at a time is a current decision and a named
    /// temporary one, not a property of the panel.
    ///
    /// **No queue-wide ETA to go with it**, and that is the decision here rather
    /// than an omission. An ETA for the whole queue needs the total size of
    /// everything still to come, and the daemon does not learn a file's size
    /// until it starts that file — so in a queue of forty-seven, forty-six of
    /// the totals are the wire's zero. Summing what is known produces "about 2
    /// min left" for a queue with half an hour in it; the estimate would be
    /// wrong by the amount nobody can see, and it would get *worse* the bigger
    /// the transfer, which is the countdown every other client is distrusted
    /// for. The per-job ETA on the running row is the one we can actually
    /// compute, so it is the only one claimed.
    pub throughput: Option<String>,
    /// True when "Clear finished" would remove something.
    ///
    /// `Done` only, matching what the daemon's `clear_finished` actually does.
    /// A failed job is *terminal* but not *clearable*: it is dismissed with its
    /// own Cancel, deliberately, because a failure that disappeared when you
    /// tidied up is a failure you never read.
    pub has_clearable: bool,
    /// True when there is work to stop. Gates "Cancel all".
    pub has_pending: bool,
}

impl Panel {
    #[must_use]
    pub fn of(jobs: &[JobView]) -> Panel {
        // With the divider near its default height, only one job may fit.
        // Show live work first, preserving daemon order within each group.
        // Selection and actions follow job IDs even as a job changes group.
        let mut rows: Vec<JobRow> = jobs.iter().map(JobRow::of).collect();
        rows.sort_by_key(|r| match r.state {
            State::Running | State::Finishing => 0,
            State::Failed | State::Review | State::Unknown(_) => 1,
            State::Queued => 2,
            State::Paused => 3,
            State::Done => 4,
        });
        let count = |s: &State| rows.iter().filter(|r| r.state == *s).count();
        let retrying = jobs
            .iter()
            .filter(|j| j.state == "failed" && j.will_retry)
            .count();
        let unknown = rows
            .iter()
            .filter(|r| matches!(r.state, State::Unknown(_)))
            .count();
        let mut parts = Vec::new();
        for (n, label) in [
            (count(&State::Running), "transferring"),
            (count(&State::Finishing), "finishing"),
            (count(&State::Review), "for review"),
            (count(&State::Queued), "waiting"),
            (count(&State::Paused), "paused"),
            (retrying, "retrying"),
            (count(&State::Done), "done"),
            (count(&State::Failed) - retrying, "failed"),
            (unknown, "unknown"),
        ] {
            if n != 0 {
                parts.push(format!("{n} {label}"));
            }
        }

        // Saturating, because this is a sum of numbers that came off a bus: a
        // client that overflowed here would wrap a fast transfer round to a slow
        // one, which is the least useful way for an arithmetic bug to show up.
        let moving = jobs
            .iter()
            .filter(|j| State::from_wire(&j.state) == State::Running)
            .fold(0u64, |acc, j| acc.saturating_add(j.bytes_per_second));

        Panel {
            summary: if parts.is_empty() {
                "Nothing queued.".to_owned()
            } else {
                parts.join(" · ")
            },
            throughput: human_rate(moving),
            has_clearable: rows.iter().any(|r| r.state == State::Done),
            has_pending: rows.iter().any(|r| r.state.is_cancellable()),
            rows,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(state: &str, done: u64, total: u64) -> JobView {
        JobView {
            id: 1,
            direction: "download".to_owned(),
            op: "download".to_owned(),
            target: "/srv/www/app.js".to_owned(),
            host: "prod".to_owned(),
            local: "/home/u/Downloads/app.js".to_owned(),
            remote: "/srv/www/app.js".to_owned(),
            state: state.to_owned(),
            detail: String::new(),
            bytes_done: done,
            bytes_total: total,
            bytes_per_second: 0,
            will_retry: false,
        }
    }

    /// A running transfer with a measured speed.
    fn moving(done: u64, total: u64, rate: u64) -> JobView {
        JobView {
            state: "running".to_owned(),
            bytes_per_second: rate,
            ..job("running", done, total)
        }
    }

    #[test]
    fn an_unconfirmed_change_refreshes_the_folder_and_cannot_be_retried() {
        let mut item = job("failed", 20, 20);
        item.detail = "Review required. The server did not confirm the change.".into();
        let panel = Panel::of(&[item.clone()]);
        let row = &panel.rows[0];
        assert_eq!(actions_for(&row.state), [JobAction::Cancel]);
        assert_eq!(primary_action(&row.state), None);
        assert!(row.detail.contains("Review required"));
        assert!(row.title.contains("prod") && row.title.contains("/srv/www/app.js"));
        assert!(!panel.has_pending);
        let run = finished_run(std::slice::from_ref(&item)).unwrap();
        assert!(!run.is_clean());
        assert_eq!(run.sentence(), "Check both folders for app.js");
        assert!(row.state.is_finished());
        let mut seen = HashSet::new();
        assert!(changes(&[item.clone()], &mut seen, "prod", "/home/u/Downloads", "/").local);
        assert!(!changes(&[item], &mut seen, "prod", "/home/u/Downloads", "/").local);
    }

    /// A job that moves no bytes.
    fn operation(op: &str, state: &str) -> JobView {
        JobView {
            id: 1,
            direction: String::new(),
            op: op.to_owned(),
            target: "/srv/www/app.js".to_owned(),
            host: "prod".to_owned(),
            local: String::new(),
            remote: "/srv/www/app.js".to_owned(),
            state: state.to_owned(),
            detail: String::new(),
            bytes_done: 0,
            bytes_total: 0,
            bytes_per_second: 0,
            will_retry: false,
        }
    }

    // ---- which pane a job changed ------------------------------------------

    #[test]
    fn downloads_land_here_and_remote_operations_stay_on_the_server() {
        // Everything else happens on the server — including the jobs that move
        // no bytes. Asking "is it an upload" instead was right for two kinds
        // and wrong for four.
        let down = job("done", 10, 10);
        let d = destination(&down);
        assert!(!d.to_remote);
        assert_eq!(d.dir, "/home/u/Downloads");

        let mut up = job("done", 10, 10);
        up.direction = "upload".to_owned();
        assert!(destination(&up).to_remote);

        for op in ["delete", "rename", "new folder"] {
            let j = operation(op, "done");
            let d = destination(&j);
            assert!(d.to_remote, "{op} happens on the server");
            assert_eq!(d.dir, "/srv/www", "and this is the directory it changed");
        }
    }

    #[test]
    fn removing_local_folders_after_a_move_refreshes_the_local_pane() {
        let mut folder = operation("delete", "done");
        folder.local = "/work/project".into();
        folder.remote.clear();
        assert_eq!(
            destination(&folder),
            Destination {
                to_remote: false,
                dir: "/work".into()
            }
        );
    }

    #[test]
    fn the_last_byte_does_not_mean_the_transfer_has_finished() {
        for direction in ["upload", "download"] {
            let mut transfer = job("running", 10, 10);
            transfer.direction = direction.into();
            transfer.op = direction.into();
            let row = JobRow::of(&transfer);
            assert!(row.detail.contains("Checking"), "{}", row.detail);
            assert!(!row.state.is_finished());
            assert!(actions_for(&row.state).contains(&JobAction::Pause));
        }
    }

    #[test]
    fn a_move_that_copied_but_could_not_remove_refreshes_both_ends() {
        let mut seen = HashSet::new();
        let mut transfer = job("failed", 10, 10);
        transfer.op = "move".into();
        let update = |seen: &mut HashSet<_>, j: &JobView| {
            changes(
                std::slice::from_ref(j),
                seen,
                "prod",
                "/home/u/Downloads",
                "/srv/www",
            )
        };
        transfer.will_retry = true;
        assert_eq!(update(&mut seen, &transfer), Refresh::default());
        transfer.will_retry = false;
        assert_eq!(
            update(&mut seen, &transfer),
            Refresh {
                local: true,
                remote: true
            }
        );
        assert_eq!(update(&mut seen, &transfer), Refresh::default());
        transfer.state = "running".into();
        assert!(JobRow::of(&transfer).detail.contains("Verifying"));
    }

    #[test]
    fn a_batch_refreshes_only_the_affected_host_and_both_ends_of_a_move_once() {
        let mut first = job("done", 10, 10);
        first.direction = "upload".into();
        first.op = "move".into();
        let mut second = first.clone();
        second.id += 1;
        let batch = [first, second];
        let mut seen = HashSet::new();
        let update = |seen: &mut HashSet<u64>, host: &str| {
            changes(&batch, seen, host, "/home/u/Downloads", "/srv/www")
        };
        assert_eq!(
            update(&mut seen, "dev"),
            Refresh {
                local: true,
                remote: false
            }
        );
        seen.clear();
        assert_eq!(
            update(&mut seen, "prod"),
            Refresh {
                local: true,
                remote: true
            }
        );
        assert_eq!(update(&mut seen, "prod"), Refresh::default());
        assert_eq!(
            changes(&[], &mut seen, "prod", "/", "/"),
            Refresh::default()
        );
        assert!(seen.is_empty());
    }

    // ---- the wire compromises ----------------------------------------------

    #[test]
    fn an_unknown_total_means_unknown_and_never_complete() {
        // The daemon sends 0 for "we do not know yet". A full bar here would
        // report a finished transfer that has not started.
        let row = JobRow::of(&job("running", 0, 0));
        assert_eq!(row.progress, None);
        assert!(row.detail.contains("so far"), "{}", row.detail);
        assert!(!row.detail.contains(" of 0"), "{}", row.detail);
    }

    #[test]
    fn progress_cannot_run_past_the_end() {
        // The total comes from a remote server; a file that grew after it was
        // sized must not push the bar past 1.0.
        assert_eq!(JobRow::of(&job("running", 300, 100)).progress, Some(1.0));
        assert_eq!(JobRow::of(&job("running", 50, 100)).progress, Some(0.5));
        assert_eq!(JobRow::of(&job("queued", 0, 100)).progress, Some(0.0));
    }

    #[test]
    fn an_unrecognised_state_is_kept_rather_than_guessed() {
        // The daemon and the window are separate processes on separate release
        // schedules. Folding a newer state into "done" would report success for
        // something that did not happen.
        let row = JobRow::of(&job("verifying", 10, 100));
        assert_eq!(row.state, State::Unknown("verifying".to_owned()));
        assert!(!row.state.is_finished());
        assert_eq!(row.state.css_class(), "job-waiting");
    }

    // ---- what a row says ----------------------------------------------------

    #[test]
    fn a_row_is_titled_with_the_file_the_user_picked() {
        assert_eq!(JobRow::of(&job("queued", 0, 1)).title, "app.js");

        let mut up = job("queued", 0, 1);
        up.direction = "upload".to_owned();
        up.op = "upload".to_owned();
        up.local = "/home/u/dist/index.html".to_owned();
        up.remote = "/srv/www/index.html".to_owned();
        // The daemon works this out; the window reads it. Deriving it here too
        // was one more place for the two to drift.
        up.target = up.local.clone();
        assert_eq!(JobRow::of(&up).title, "index.html");

        // "Keep both" is where the two ends stop sharing a name. The row is
        // titled with what the user picked, not with the answer they were given
        // when they were asked about the clash.
        let mut renamed = job("queued", 0, 1);
        renamed.direction = "upload".to_owned();
        renamed.op = "upload".to_owned();
        renamed.local = "/home/u/dist/report.txt".to_owned();
        renamed.remote = "/srv/www/report (2).txt".to_owned();
        renamed.target = renamed.local.clone();
        assert_eq!(JobRow::of(&renamed).title, "report.txt");
    }

    #[test]
    fn a_job_that_moves_no_bytes_says_what_it_is_doing_instead_of_a_size() {
        // A delete has one path and no direction. Reporting "0 B ← prod" would
        // be drawing an arrow for bytes that never went anywhere, on a row
        // whose whole point is that something is about to be gone.
        let row = JobRow::of(&operation("delete", "running"));
        assert_eq!(row.title, "app.js");
        assert_eq!(row.detail, "delete · prod");
        assert_eq!(
            row.progress, None,
            "and no bar, because there is no total to be a fraction of"
        );

        let done = JobRow::of(&operation("rename", "done"));
        assert_eq!(done.detail, "rename · prod");
    }

    #[test]
    fn a_move_is_a_transfer_row_and_still_draws_its_progress() {
        // It moves bytes, so it gets a bar and a size like any transfer — the
        // removal at the end is not something the row has to say, because the
        // row is about the part that takes time.
        let mut j = job("running", 512, 1024);
        j.op = "move".to_owned();
        let row = JobRow::of(&j);
        assert_eq!(row.progress, Some(0.5));
        assert!(row.detail.contains("of"), "{}", row.detail);
        assert!(
            row.detail.contains('←'),
            "still has a direction: {}",
            row.detail
        );
    }

    #[test]
    fn a_failed_operation_still_spends_the_row_on_the_reason() {
        let mut j = operation("delete", "failed");
        j.detail = "could not delete /srv/www/app.js: permission denied".to_owned();
        assert_eq!(
            JobRow::of(&j).detail,
            "could not delete /srv/www/app.js: permission denied"
        );
    }

    #[test]
    fn a_failure_spends_the_row_on_the_reason() {
        let mut j = job("failed", 12, 100);
        j.detail = "could not connect to prod: no route to host (attempt 3)".to_owned();
        let row = JobRow::of(&j);
        assert_eq!(row.detail, j.detail);
        assert_eq!(row.state.css_class(), "job-failed");
    }

    #[test]
    fn direction_is_visible_in_the_row_itself() {
        assert!(JobRow::of(&job("running", 1, 100)).detail.contains('←'));
        let mut up = job("running", 1, 100);
        up.direction = "upload".to_owned();
        assert!(JobRow::of(&up).detail.contains('→'));
    }

    // ---- the panel ----------------------------------------------------------

    #[test]
    fn a_finished_job_names_the_directory_that_is_now_stale() {
        let down = job("done", 2, 2);
        assert_eq!(
            destination(&down),
            Destination {
                to_remote: false,
                dir: "/home/u/Downloads".to_owned()
            }
        );

        let mut up = job("done", 2, 2);
        up.direction = "upload".to_owned();
        assert_eq!(
            destination(&up),
            Destination {
                to_remote: true,
                dir: "/srv/www".to_owned()
            }
        );
    }

    #[test]
    fn a_destination_at_the_root_is_still_a_directory() {
        // `parent_of("/app.js")` is "/", and a pane sitting at "/" must still be
        // refreshed. Falling back to something else here would silently skip it.
        let mut j = job("done", 1, 1);
        j.local = "/app.js".to_owned();
        assert_eq!(destination(&j).dir, "/");
    }

    #[test]
    fn a_running_row_says_how_fast_and_how_long() {
        let row = JobRow::of(&moving(3_000_000, 12_000_000, 1_500_000));
        assert!(row.detail.contains("1.4 MB/s"), "{}", row.detail);
        // 9 MB left at 1.5 MB/s is six seconds, which is inside "a few".
        assert!(row.detail.contains("a few seconds left"), "{}", row.detail);
    }

    #[test]
    fn a_speed_appears_before_an_eta_can() {
        // The daemon measures a rate about a second in; it does not know the
        // file's size until it asks. So there is a real window in which the
        // speed is known and the time left is not, and the row has to survive
        // it without inventing the half it is missing.
        let row = JobRow::of(&moving(3_000_000, 0, 1_500_000));
        assert!(row.detail.contains("so far"), "{}", row.detail);
        assert!(row.detail.contains("1.4 MB/s"), "{}", row.detail);
        assert!(!row.detail.contains("left"), "{}", row.detail);
    }

    #[test]
    fn a_job_that_is_not_moving_claims_no_speed() {
        // The daemon sends zero for every one of these, so the row must not
        // print "0 B/s" — which reads as a stall, and for a queued job is a
        // statement about work that has not begun.
        for state in ["queued", "paused"] {
            let row = JobRow::of(&job(state, 1_000, 8_000));
            assert!(!row.detail.contains("/s"), "{state}: {}", row.detail);
            assert!(!row.detail.contains("left"), "{state}: {}", row.detail);
        }
    }

    #[test]
    fn a_finished_job_has_no_time_left_whatever_speed_it_had() {
        let done = JobView {
            bytes_per_second: 1_500_000,
            ..job("done", 12_000_000, 12_000_000)
        };
        // Belt and braces on top of the daemon clearing the rate when a job
        // stops running: even if a stale one reached the wire, a completed
        // transfer has nothing remaining to put a time on.
        assert_eq!(eta_of(&done), None, "nothing remains, so nothing is left");
    }

    #[test]
    fn an_absurd_total_at_a_crawl_has_no_eta_rather_than_a_crash() {
        let crawl = JobView {
            bytes_per_second: 1,
            ..job("running", 0, u64::MAX)
        };
        assert_eq!(eta_of(&crawl), None);
    }

    #[test]
    fn an_eta_is_never_invented_from_half_the_facts() {
        // No rate: the total alone says nothing about when.
        assert_eq!(eta_of(&job("running", 1_000, 8_000)), None);
        // No total: the rate alone says nothing about how much is coming.
        assert_eq!(eta_of(&moving(1_000, 0, 500_000)), None);
        // A file that grew since it was sized must not produce an ETA out of a
        // negative remainder.
        assert_eq!(eta_of(&moving(9_000, 8_000, 500_000)), None);
    }

    #[test]
    fn an_eta_is_hedged_and_gets_coarser_as_it_gets_longer() {
        assert_eq!(human_eta(Duration::from_secs(3)), "a few seconds left");
        assert_eq!(human_eta(Duration::from_secs(9)), "a few seconds left");
        assert_eq!(human_eta(Duration::from_secs(12)), "about 10 sec left");
        assert_eq!(human_eta(Duration::from_secs(38)), "about 40 sec left");
        // The seconds bucket stops before it can round to a minute said the
        // long way round.
        assert_eq!(human_eta(Duration::from_secs(54)), "about 50 sec left");
        assert_eq!(human_eta(Duration::from_secs(55)), "about 1 min left");
        // Rounded up, so "about 1 min" never covers ninety seconds.
        assert_eq!(human_eta(Duration::from_secs(61)), "about 2 min left");
        assert_eq!(human_eta(Duration::from_secs(3539)), "about 59 min left");
        // Never "about 60 min": the minutes bucket hands over to hours instead.
        assert_eq!(human_eta(Duration::from_secs(3540)), "about 1 hr left");
        assert_eq!(human_eta(Duration::from_secs(3601)), "about 1 hr left");
        assert_eq!(human_eta(Duration::from_secs(9000)), "about 3 hr left");
    }

    #[test]
    fn a_rate_is_quoted_in_the_same_units_as_a_size() {
        assert_eq!(human_rate(0), None, "zero means unknown, not stalled at 0");
        assert_eq!(human_rate(512).as_deref(), Some("512 B/s"));
        assert_eq!(human_rate(8_500_000).as_deref(), Some("8.1 MB/s"));
    }

    #[test]
    fn the_panel_sums_what_is_actually_moving() {
        let jobs = vec![
            moving(1, 100, 4_000_000),
            moving(1, 100, 4_500_000),
            // Waiting, so contributing nothing — including the stale rate a
            // paused job would carry if the daemon ever let one through.
            JobView {
                bytes_per_second: 9_000_000,
                ..job("paused", 1, 100)
            },
        ];
        assert_eq!(Panel::of(&jobs).throughput.as_deref(), Some("8.1 MB/s"));
    }

    #[test]
    fn an_idle_panel_reports_no_speed_rather_than_zero() {
        assert_eq!(Panel::of(&[]).throughput, None);
        assert_eq!(Panel::of(&[job("queued", 0, 100)]).throughput, None);
        assert_eq!(Panel::of(&[job("done", 100, 100)]).throughput, None);
    }

    /// A failure the daemon has given up on.
    fn gave_up(target: &str) -> JobView {
        JobView {
            target: target.to_owned(),
            will_retry: false,
            ..job("failed", 1, 8)
        }
    }

    #[test]
    fn a_run_still_going_has_no_verdict() {
        for state in ["queued", "running", "paused"] {
            assert_eq!(
                finished_run(&[job("done", 8, 8), job(state, 1, 8)]),
                None,
                "{state} is still to come"
            );
        }
    }

    #[test]
    fn a_failure_the_daemon_will_retry_does_not_end_the_run() {
        // The whole reason this report can be trusted. A first attempt that lost
        // its connection sits in "failed" for the backoff and then goes back to
        // queued; announcing "1 failed" there would be crying wolf about work
        // the daemon was two seconds from finishing.
        let retrying = JobView {
            will_retry: true,
            ..job("failed", 1, 8)
        };
        assert_eq!(finished_run(&[job("done", 8, 8), retrying]), None);
    }

    #[test]
    fn a_run_that_has_given_up_is_over() {
        let run = finished_run(&[job("done", 8, 8), gave_up("/srv/app.js")])
            .expect("nothing is still to come");
        assert_eq!(run.finished, 1);
        assert_eq!(run.failed, vec!["/srv/app.js".to_owned()]);
        assert!(!run.is_clean());
    }

    #[test]
    fn an_empty_queue_is_not_a_run_that_just_ended() {
        // Notably after "Clear finished", which empties the panel and must not
        // read as a batch having just completed.
        assert_eq!(finished_run(&[]), None);
    }

    #[test]
    fn an_unrecognised_state_is_assumed_to_be_going_somewhere() {
        // Declaring a run over on the strength of a word this build does not
        // know is how a newer daemon gets a summary that omits its work.
        assert_eq!(finished_run(&[job("uploading-to-tape", 1, 8)]), None);
    }

    #[test]
    fn a_clean_run_says_so_without_shouting() {
        let all_good = |n: usize| {
            finished_run(&vec![job("done", 8, 8); n])
                .expect("all done")
                .sentence()
        };
        assert_eq!(all_good(1), "Finished.");
        assert_eq!(all_good(47), "All 47 finished.");
    }

    #[test]
    fn a_run_with_failures_leads_with_what_worked_and_then_names_them() {
        let mut jobs = vec![job("done", 8, 8); 44];
        jobs.push(gave_up("/srv/www/deploy.tar.gz"));
        jobs.push(gave_up("/srv/www/vendor.js"));
        jobs.push(gave_up("/srv/www/theme.css"));
        let run = finished_run(&jobs).expect("nothing pending");
        assert_eq!(
            run.sentence(),
            "44 finished, 3 failed: deploy.tar.gz, vendor.js, theme.css"
        );
    }

    #[test]
    fn a_long_list_of_failures_is_capped_and_the_count_carries_the_rest() {
        let jobs: Vec<JobView> = (0..9).map(|i| gave_up(&format!("/srv/f{i}.js"))).collect();
        let run = finished_run(&jobs).expect("nothing pending");
        // Named, not just counted — but a wall of names is not a message.
        assert_eq!(
            run.sentence(),
            "Nothing finished. 9 failed: f0.js, f1.js, f2.js and 6 more"
        );
    }

    #[test]
    fn a_row_says_whether_a_failure_is_coming_back() {
        let retrying = JobView {
            detail: "connection reset (attempt 2)".to_owned(),
            will_retry: true,
            ..job("failed", 1, 8)
        };
        assert_eq!(
            JobRow::of(&retrying).detail,
            "connection reset (attempt 2) — trying again"
        );
        // And one the daemon has finished with says only what went wrong, so
        // the two are never the same red row meaning opposite things.
        let final_failure = JobView {
            detail: "connection reset (attempt 5)".to_owned(),
            ..gave_up("/srv/a.js")
        };
        assert_eq!(
            JobRow::of(&final_failure).detail,
            "connection reset (attempt 5)"
        );
    }

    #[test]
    fn an_empty_queue_says_so() {
        let p = Panel::of(&[]);
        assert_eq!(p.summary, "Nothing queued.");
        assert!(p.rows.is_empty());
        assert!(!p.has_clearable);
        assert!(!p.has_pending, "an empty queue offers neither button");
    }

    #[test]
    fn a_small_queue_shows_current_work_ahead_of_old_receipts() {
        let mut jobs = [
            job("done", 2, 2),
            job("queued", 0, 2),
            job("running", 1, 2),
            job("paused", 0, 2),
            job("running", 1, 2),
        ];
        for (index, job) in jobs.iter_mut().enumerate() {
            job.id = index as u64;
        }
        let panel = Panel::of(&jobs);
        assert_eq!(
            panel.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
            [2, 4, 1, 3, 0]
        );
        assert_eq!(jobs[0].id, 0);
    }

    #[test]
    fn a_paused_or_unfamiliar_job_never_appears_as_an_empty_queue() {
        assert_eq!(Panel::of(&[job("paused", 1, 3)]).summary, "1 paused");
        assert_eq!(Panel::of(&[job("future", 1, 3)]).summary, "1 unknown");
        let mut retry = job("failed", 1, 3);
        retry.will_retry = true;
        assert_eq!(Panel::of(&[retry]).summary, "1 retrying");
    }

    #[test]
    fn the_summary_counts_every_state_it_can_name() {
        let jobs = [
            job("running", 1, 2),
            job("queued", 0, 2),
            job("queued", 0, 2),
            job("done", 2, 2),
            job("failed", 1, 2),
        ];
        assert_eq!(
            Panel::of(&jobs).summary,
            "1 transferring · 2 waiting · 1 done · 1 failed"
        );
    }

    #[test]
    fn a_failure_is_never_dropped_from_the_summary() {
        // The one count a user needs even when everything else looks fine.
        let p = Panel::of(&[job("failed", 0, 0)]);
        assert!(p.summary.contains("1 failed"), "{}", p.summary);
    }

    #[test]
    fn clearing_offers_exactly_what_the_daemon_would_clear() {
        // The daemon's `clear_finished` removes `Done` and nothing else.
        // Offering the button for a failed job promised something it does not
        // do, and the row stayed put after the user pressed it.
        assert!(Panel::of(&[job("done", 2, 2)]).has_clearable);
        assert!(!Panel::of(&[job("failed", 1, 2)]).has_clearable);
        assert!(!Panel::of(&[job("running", 1, 2)]).has_clearable);
        assert!(!Panel::of(&[job("queued", 0, 2)]).has_clearable);
    }

    #[test]
    fn cancel_all_is_offered_only_while_something_is_unfinished() {
        assert!(Panel::of(&[job("running", 1, 2)]).has_pending);
        assert!(Panel::of(&[job("queued", 0, 2)]).has_pending);
        assert!(Panel::of(&[job("paused", 1, 2)]).has_pending);
        // A failure counts: the daemon's cancel_all removes it, so the button
        // that says "cancel all" must appear for it and count it.
        assert!(Panel::of(&[job("failed", 1, 2)]).has_pending);
        assert!(!Panel::of(&[job("done", 2, 2)]).has_pending);
        assert!(!Panel::of(&[]).has_pending);
    }

    // ---- per-job controls ----------------------------------------------------

    #[test]
    fn every_state_offers_a_way_out_of_the_queue_except_the_one_that_has_left() {
        for wire in ["queued", "running", "paused", "failed", "something-new"] {
            let actions = actions_for(&State::from_wire(wire));
            assert!(
                actions.contains(&JobAction::Cancel),
                "{wire} left the user stuck with the row"
            );
        }
        assert!(actions_for(&State::Done).is_empty());
    }

    #[test]
    fn only_a_failed_job_offers_a_retry() {
        // Retrying something that has not failed would restart work already in
        // progress, throwing away the bytes it had moved.
        assert_eq!(
            actions_for(&State::Failed),
            [JobAction::Retry, JobAction::Cancel]
        );
        for other in [State::Queued, State::Running, State::Paused, State::Done] {
            assert!(
                !actions_for(&other).contains(&JobAction::Retry),
                "{other:?}"
            );
        }
    }

    #[test]
    fn pause_and_resume_are_never_offered_together() {
        // One button in one place that changes meaning, not two that contradict.
        for wire in ["queued", "running", "paused", "failed", "done", "odd"] {
            let a = actions_for(&State::from_wire(wire));
            assert!(
                !(a.contains(&JobAction::Pause) && a.contains(&JobAction::Resume)),
                "{wire}: {a:?}"
            );
        }
        assert!(actions_for(&State::Paused).contains(&JobAction::Resume));
        assert!(actions_for(&State::Running).contains(&JobAction::Pause));
    }

    #[test]
    fn the_primary_key_never_removes_anything() {
        // Enter on a list is pressed by reflex. Whatever it does must be
        // something a user can undo by pressing it again, or at worst repeat.
        for wire in ["queued", "running", "paused", "failed", "done", "odd"] {
            let state = State::from_wire(wire);
            assert_ne!(
                primary_action(&state),
                Some(JobAction::Cancel),
                "{wire}: Enter would delete a row"
            );
        }
        assert_eq!(primary_action(&State::Running), Some(JobAction::Pause));
        assert_eq!(primary_action(&State::Paused), Some(JobAction::Resume));
        assert_eq!(primary_action(&State::Failed), Some(JobAction::Retry));
        assert_eq!(primary_action(&State::Done), None, "nothing left to do");
        assert_eq!(primary_action(&State::Unknown("x".into())), None);
    }

    #[test]
    fn an_unrecognised_state_is_not_guessed_at_beyond_cancelling() {
        // Pausing something whose meaning this build does not know is a guess;
        // removing it from a queue is not.
        assert_eq!(
            actions_for(&State::Unknown("verifying".to_owned())),
            [JobAction::Cancel]
        );
    }
}
