// SPDX-License-Identifier: GPL-3.0-or-later

//! How big a folder is, which a listing cannot say.
//!
//! A pane shows a file's size because the listing carried it. A directory's
//! size is the sum of everything under it, and over SFTP that is one round trip
//! per directory — a home folder is a minute of holding the session, and a
//! listing that did that on arrival would make every navigation a minute long.
//! So measuring is an **explicit action**, with progress while it runs and a
//! way to stop it, and the answer is written into the size column of the rows
//! that were measured and nowhere else.
//!
//! The walk that does the work is the one `transfer_plan` already relies on,
//! with its three guards (a visited set, a depth cap, an entry cap); this
//! module is what the panes do with what it finds — the running count, the
//! sentence under the panes, what the size cell says when the walk did not
//! reach the end — and it is pure so all of that is tested without a display.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::browse_view::{human_size, Kind, Row};
use crate::transfer_plan::Found;

/// What a walk has counted so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
}

impl Tally {
    /// Count one thing the walk found.
    pub fn add(&mut self, found: &Found) {
        if found.is_dir {
            self.dirs += 1;
        } else {
            self.files += 1;
            self.bytes = self.bytes.saturating_add(found.len);
        }
    }

    /// Both counts together, for a running total across several folders.
    #[must_use]
    pub fn plus(self, other: Tally) -> Tally {
        Tally {
            files: self.files + other.files,
            dirs: self.dirs + other.dirs,
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }
}

/// Why a walk ended before it had seen everything.
///
/// A value rather than a message, so the size cell can say "at least" without
/// reading prose to find out whether the number is complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Halt {
    /// The user asked it to stop.
    Stopped,
    /// The entry cap, which exists so that measuring `/` is a bounded mistake.
    TooMany(usize),
    /// A missing, ambiguous or unsafe path must never look like an empty
    /// source folder to a mirror, or a completed delete plan.
    Incomplete(String),
}

impl Halt {
    pub fn reason(self) -> String {
        match self {
            Self::Stopped => "The walk was stopped.".into(),
            Self::TooMany(cap) => {
                format!("That is more than {cap} items. Please narrow the selection.")
            }
            Self::Incomplete(reason) => reason,
        }
    }

    pub fn special(path: &str) -> Self {
        Self::Incomplete(format!(
            "{path} is a link or special file. Select ordinary files or folders instead."
        ))
    }

    pub fn depth(path: &str) -> Self {
        Self::Incomplete(format!(
            "{path} is nested too deeply. Open a folder farther down and try again."
        ))
    }
}

/// What a running walk is told to watch: a stop flag, and somewhere to report.
///
/// Both optional in effect — a plain copy walk has no reporter and nothing
/// stops it — so the same walk serves transfers and measuring without two
/// copies of the guards. Reports are throttled here rather than by the
/// receiver: a local walk lists thousands of directories a second, and a
/// channel filling with a message per directory is memory spent on updates
/// nobody will see.
pub struct Watch {
    stop: Option<Arc<AtomicBool>>,
    progress: Option<tokio::sync::mpsc::UnboundedSender<Tally>>,
    last_report: Instant,
}

/// How often the count on screen moves. Four times a second is enough to look
/// alive and too slow to look like a slot machine.
const REPORT_EVERY: Duration = Duration::from_millis(250);

impl Watch {
    /// A walk nobody is watching and nothing can stop: what a copy uses.
    #[must_use]
    pub fn none() -> Watch {
        Watch {
            stop: None,
            progress: None,
            last_report: Instant::now(),
        }
    }

    /// A walk that reports into `progress` and stops when `stop` is set.
    #[must_use]
    pub fn reporting(
        stop: Arc<AtomicBool>,
        progress: tokio::sync::mpsc::UnboundedSender<Tally>,
    ) -> Watch {
        Watch {
            stop: Some(stop),
            progress: Some(progress),
            last_report: Instant::now(),
        }
    }

    /// Has the user asked the walk to stop?
    #[must_use]
    pub fn stopped(&self) -> bool {
        self.stop
            .as_ref()
            .is_some_and(|s| s.load(Ordering::Relaxed))
    }

    /// Report `tally`, if it has been long enough since the last one.
    pub fn note(&mut self, tally: Tally) {
        let Some(tx) = &self.progress else {
            return;
        };
        if self.last_report.elapsed() < REPORT_EVERY {
            return;
        }
        self.last_report = Instant::now();
        let _ = tx.send(tally);
    }
}

/// The folders in a selection, which are the rows a measurement is about.
///
/// Files are left out rather than refused: their size is already in the
/// column, and a user who sweeps a mixed selection and presses the key wants
/// the folders in it measured, not a lecture about the files.
#[must_use]
pub fn candidates(selected: &[Row]) -> Vec<String> {
    selected
        .iter()
        .filter(|r| r.kind == Kind::Dir)
        .map(|r| r.name.clone())
        .collect()
}

/// What to say when the key was pressed and there is nothing to measure.
#[must_use]
pub fn nothing_to_measure(selected: usize) -> &'static str {
    if selected == 0 {
        "Select a folder first — then Ctrl+I adds up what is inside it."
    } else {
        "Files already show their size. Select a folder to measure it."
    }
}

/// The status line while a measurement runs.
///
/// Names the folder rather than the count of folders, because the user picked
/// it a moment ago and "measuring 3 folders" tells them nothing they did not
/// know; the running total is the part that changes. Says how to stop, since
/// the only control is a key.
#[must_use]
pub fn progress_line(name: &str, so_far: Tally) -> String {
    format!(
        "Measuring {name}… {} {}, {} so far · Esc stops",
        thousands(so_far.files),
        plural(so_far.files, "file"),
        human_size(so_far.bytes),
    )
}

/// The status line when the measurement is over, complete or not.
///
/// An incomplete answer is said to be one. "3.4 GB" for a walk that stopped
/// halfway is a wrong number wearing the confidence of a right one, and the
/// user has no way to tell which they got.
#[must_use]
pub fn result_line(names: &[String], total: Tally, halt: Option<Halt>) -> String {
    let what = match names {
        [] => "Nothing".to_owned(),
        [one] => one.clone(),
        many => format!("{} folders", many.len()),
    };
    let counts = format!(
        "{} {} in {} {}",
        thousands(total.files),
        plural(total.files, "file"),
        thousands(total.dirs),
        plural(total.dirs, "folder"),
    );
    match halt {
        None => format!("{what}: {counts}, {}", human_size(total.bytes)),
        Some(Halt::Stopped) => format!(
            "Stopped measuring {what} at {counts}, at least {}",
            human_size(total.bytes)
        ),
        Some(Halt::Incomplete(reason)) => {
            format!("Counted at least {}. {reason}", human_size(total.bytes))
        }
        Some(Halt::TooMany(cap)) => format!(
            "{what} has more than {} items — counted {counts}, at least {}",
            thousands(cap as u64),
            human_size(total.bytes)
        ),
    }
}

/// What the size column shows for a measured folder.
///
/// The "at least" mark is the whole reason `Halt` is a value: it must not be
/// possible to write a complete-looking number for an incomplete walk.
#[must_use]
pub fn cell(bytes: u64, halt: Option<Halt>) -> String {
    match halt {
        None => human_size(bytes),
        Some(_) => format!("≥ {}", human_size(bytes)),
    }
}

/// `1204` as `1,204`. Counts of files run into the tens of thousands, where an
/// unbroken run of digits is a number people misread by a factor of ten.
#[must_use]
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn plural(n: u64, unit: &str) -> String {
    if n == 1 {
        unit.to_owned()
    } else {
        format!("{unit}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, kind: Kind) -> Row {
        Row {
            name: name.to_owned(),
            kind,
            size: None,
            mode: None,
            world_writable: false,
        }
    }

    #[test]
    fn a_tally_counts_files_and_folders_apart_and_sums_only_files() {
        let mut t = Tally::default();
        t.add(&Found::dir("a"));
        t.add(&Found::file("a/x").sized(10));
        t.add(&Found::file("a/y").sized(5));
        assert_eq!(
            t,
            Tally {
                files: 2,
                dirs: 1,
                bytes: 15
            }
        );
        // A directory's own `len` is the inode size the listing gave it, which
        // is a fact about the filesystem and not about the contents.
        t.add(&Found::dir("b").sized(4096));
        assert_eq!(t.bytes, 15);
    }

    #[test]
    fn a_tally_never_overflows() {
        let mut t = Tally {
            bytes: u64::MAX - 1,
            ..Tally::default()
        };
        t.add(&Found::file("big").sized(10));
        assert_eq!(t.bytes, u64::MAX);
    }

    #[test]
    fn only_the_folders_in_a_selection_are_measured() {
        let rows = [
            row("..", Kind::Parent),
            row("notes", Kind::Dir),
            row("plan.md", Kind::File),
            row("src", Kind::Dir),
        ];
        assert_eq!(candidates(&rows), vec!["notes", "src"]);
    }

    #[test]
    fn the_empty_cases_say_what_to_do_next() {
        assert!(nothing_to_measure(0).contains("Select a folder"));
        // A selection of files only: the key did nothing, and the reason is
        // that the answer is already on screen.
        assert!(nothing_to_measure(2).contains("already show"));
    }

    #[test]
    fn the_progress_line_names_the_folder_and_says_how_to_stop() {
        let line = progress_line(
            "notes",
            Tally {
                files: 1204,
                dirs: 7,
                bytes: 3 * 1024 * 1024,
            },
        );
        assert_eq!(
            line,
            "Measuring notes… 1,204 files, 3.0 MB so far · Esc stops"
        );
        assert_eq!(
            progress_line("x", Tally::default()),
            "Measuring x… 0 files, 0 B so far · Esc stops"
        );
    }

    #[test]
    fn a_complete_result_gives_a_plain_number() {
        let t = Tally {
            files: 1,
            dirs: 1,
            bytes: 2048,
        };
        assert_eq!(
            result_line(&["notes".to_owned()], t, None),
            "notes: 1 file in 1 folder, 2.0 KB"
        );
        assert_eq!(cell(2048, None), "2.0 KB");
    }

    #[test]
    fn an_incomplete_result_is_never_dressed_as_a_complete_one() {
        // The safety property of this module: a walk that did not finish
        // cannot produce a cell or a sentence that reads as if it had.
        let t = Tally {
            files: 50_000,
            dirs: 400,
            bytes: 1024 * 1024 * 1024,
        };
        let stopped = result_line(&["home".to_owned()], t, Some(Halt::Stopped));
        assert!(stopped.starts_with("Stopped measuring home"), "{stopped}");
        assert!(stopped.contains("at least 1.0 GB"), "{stopped}");
        let capped = result_line(&["home".to_owned()], t, Some(Halt::TooMany(50_000)));
        assert!(capped.contains("more than 50,000 items"), "{capped}");
        assert!(capped.contains("at least 1.0 GB"), "{capped}");
        for halt in [Halt::Stopped, Halt::TooMany(1)] {
            assert_eq!(cell(t.bytes, Some(halt)), "≥ 1.0 GB");
        }
    }

    #[test]
    fn several_folders_are_counted_as_a_group() {
        let t = Tally {
            files: 3,
            dirs: 2,
            bytes: 0,
        };
        let line = result_line(&["a".to_owned(), "b".to_owned()], t, None);
        assert_eq!(line, "2 folders: 3 files in 2 folders, 0 B");
    }

    #[test]
    fn thousands_are_grouped() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn a_watch_with_nobody_listening_never_stops_and_never_reports() {
        let mut w = Watch::none();
        assert!(!w.stopped());
        w.note(Tally::default());
    }

    #[test]
    fn a_watch_stops_when_the_flag_is_set_and_throttles_its_reports() {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut w = Watch::reporting(Arc::clone(&stop), tx);
        assert!(!w.stopped());
        stop.store(true, Ordering::Relaxed);
        assert!(w.stopped());
        // Two notes inside one interval are one message, or a local walk
        // would queue a message per directory faster than anyone reads them.
        w.last_report = Instant::now() - REPORT_EVERY;
        w.note(Tally {
            files: 1,
            ..Tally::default()
        });
        w.note(Tally {
            files: 2,
            ..Tally::default()
        });
        assert_eq!(rx.try_recv().map(|t| t.files), Ok(1));
        assert!(rx.try_recv().is_err());
    }
}
