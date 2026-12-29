// SPDX-License-Identifier: GPL-3.0-or-later

//! Files handed to Owlery from outside, waiting to be sent somewhere.
//!
//! Dropping files on the application's icon — in a dock, a launcher, a file
//! manager's "open with" — runs `owlery --send <files>`. There is no session
//! yet, and often no window, so the files cannot go anywhere immediately. They
//! wait here, and the window says so: the connect sheet shows that files are
//! waiting and what they are, and once a session is open the browser offers to
//! send them to the folder the remote pane is showing. The user presses Send,
//! and from there it is an ordinary upload — the same walk, the same conflict
//! question, the same queue.
//!
//! **Nothing is sent without that press.** The obvious alternative — upload
//! to wherever the first connection lands — puts files in a home directory
//! the user did not choose, on a server they may have connected to for a
//! different reason. A drop on an icon says *these files*; it does not say
//! where, and this window does not guess where.
//!
//! One inbox per process, because a second `owlery --send` while the window
//! is open reaches the running instance (see `main.rs`), and the files it
//! carries should join the ones already waiting rather than open a second
//! window to hold them. The decisions — which paths are kept, what the banner
//! says — are pure and tested; the cell holding the list is the only state.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

thread_local! {
    static WAITING: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    /// Screens that draw the inbox, told when it changes. Weak, so a screen
    /// that has gone is forgotten rather than kept alive by its own banner.
    static WATCHERS: RefCell<Vec<Weak<dyn Fn()>>> = const { RefCell::new(Vec::new()) };
}

/// Decide which of `paths` can wait: the ones that exist, with duplicates and
/// anything already waiting dropped. Returns what was kept and what was not.
///
/// Exists-or-not is passed in so this is testable without touching a disk,
/// and so the caller — which has the real filesystem — is the one that asks.
#[must_use]
pub fn keep(
    paths: &[PathBuf],
    already: &[PathBuf],
    exists: impl Fn(&Path) -> bool,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut kept: Vec<PathBuf> = Vec::new();
    let mut missing = Vec::new();
    for path in paths {
        // Only an absolute path can be sent later from a different working
        // directory, and the launcher always gives one; a relative path from a
        // terminal is made absolute against where the user is now.
        let path = if path.is_absolute() {
            path.clone()
        } else {
            match std::env::current_dir() {
                Ok(cwd) => cwd.join(path),
                Err(_) => path.clone(),
            }
        };
        if !exists(&path) {
            missing.push(path);
            continue;
        }
        if already.contains(&path) || kept.contains(&path) {
            continue;
        }
        kept.push(path);
    }
    (kept, missing)
}

/// Add `paths` to the inbox and tell the screens. Returns the paths that did
/// not exist, so the caller can say so.
pub fn accept(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let (kept, missing) = WAITING.with(|w| keep(&paths, &w.borrow(), |p| p.exists()));
    if !kept.is_empty() {
        WAITING.with(|w| w.borrow_mut().extend(kept));
        notify();
    }
    missing
}

/// What is waiting, in the order it arrived.
#[must_use]
pub fn waiting() -> Vec<PathBuf> {
    WAITING.with(|w| w.borrow().clone())
}

/// Take everything that is waiting, leaving the inbox empty, and tell the
/// screens. What a Send or a Forget does.
pub fn take() -> Vec<PathBuf> {
    let taken = WAITING.with(|w| std::mem::take(&mut *w.borrow_mut()));
    if !taken.is_empty() {
        notify();
    }
    taken
}

/// Be told when the inbox changes. The screen keeps `f` alive; this holds it
/// weakly.
pub fn watch(f: &Rc<dyn Fn()>) {
    WATCHERS.with(|w| w.borrow_mut().push(Rc::downgrade(f)));
}

fn notify() {
    let live: Vec<Rc<dyn Fn()>> = WATCHERS.with(|w| {
        let mut w = w.borrow_mut();
        w.retain(|f| f.strong_count() > 0);
        w.iter().filter_map(Weak::upgrade).collect()
    });
    for f in live {
        f();
    }
}

/// What the banner says about the files that are waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Banner {
    /// "3 files waiting to be sent"
    pub headline: String,
    /// The names, and what to do next.
    pub detail: String,
    /// The button, when there is somewhere to send them.
    pub send: Option<String>,
}

/// The banner for `paths`, headed for `destination` when a session is open.
///
/// Names the files, up to a few: "3 files" alone leaves the user wondering
/// which three, and a banner about files they do not remember dropping should
/// let them check before pressing anything.
#[must_use]
pub fn banner(paths: &[PathBuf], destination: Option<&str>) -> Option<Banner> {
    if paths.is_empty() {
        return None;
    }
    let n = paths.len();
    let headline = format!(
        "{n} {} waiting to be sent",
        if n == 1 { "file" } else { "files" }
    );
    let names = sample(paths, 3);
    let (detail, send) = match destination {
        Some(folder) => (
            format!("{names} — to {folder}, the folder the remote pane is showing."),
            Some("Send here".to_owned()),
        ),
        None => (
            format!("{names} — connect to a server, then choose where they go."),
            None,
        ),
    };
    Some(Banner {
        headline,
        detail,
        send,
    })
}

/// "a.txt, b.txt and 2 more".
fn sample(paths: &[PathBuf], limit: usize) -> String {
    let names: Vec<String> = paths
        .iter()
        .take(limit)
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    let rest = paths.len().saturating_sub(limit);
    match rest {
        0 => names.join(", "),
        1 => format!("{} and 1 more", names.join(", ")),
        more => format!("{} and {more} more", names.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn only_files_that_exist_wait_and_each_waits_once() {
        let exists = |path: &Path| path != Path::new("/gone");
        let (kept, missing) = keep(&[p("/a"), p("/gone"), p("/a"), p("/b")], &[p("/b")], exists);
        assert_eq!(kept, vec![p("/a")]);
        assert_eq!(missing, vec![p("/gone")]);
    }

    #[test]
    fn a_relative_path_is_pinned_to_where_it_was_given() {
        // Sent later, from a window whose working directory is not the
        // terminal's, a relative path would point somewhere else.
        let (kept, _) = keep(&[p("notes.txt")], &[], |_| true);
        assert!(kept[0].is_absolute(), "{:?}", kept[0]);
        assert!(kept[0].ends_with("notes.txt"));
    }

    #[test]
    fn the_banner_names_the_files_and_says_what_happens_next() {
        let files = [p("/h/a.txt"), p("/h/b.txt"), p("/h/c.txt"), p("/h/d.txt")];
        let sheet = banner(&files, None).expect("something waiting");
        assert_eq!(sheet.headline, "4 files waiting to be sent");
        assert_eq!(
            sheet.detail,
            "a.txt, b.txt, c.txt and 1 more — connect to a server, then choose where they go."
        );
        // No button on the sheet: there is nowhere to send them yet.
        assert_eq!(sheet.send, None);

        let open = banner(&files[..1], Some("/srv/www")).expect("something waiting");
        assert_eq!(open.headline, "1 file waiting to be sent");
        assert!(open.detail.contains("to /srv/www"), "{}", open.detail);
        assert_eq!(open.send.as_deref(), Some("Send here"));
    }

    #[test]
    fn an_empty_inbox_has_no_banner() {
        assert_eq!(banner(&[], None), None);
        assert_eq!(banner(&[], Some("/x")), None);
    }

    #[test]
    fn the_inbox_tells_its_watchers_and_forgets_the_dead_ones() {
        use std::cell::Cell;
        let count = Rc::new(Cell::new(0));
        let c = Rc::clone(&count);
        let watcher: Rc<dyn Fn()> = Rc::new(move || c.set(c.get() + 1));
        watch(&watcher);
        // Something that exists: the test binary itself.
        let me = std::env::current_exe().expect("exe");
        assert!(accept(vec![me.clone()]).is_empty());
        assert_eq!(count.get(), 1);
        assert_eq!(waiting(), vec![me.clone()]);
        // The same file again is not a change.
        assert!(accept(vec![me.clone()]).is_empty());
        assert_eq!(count.get(), 1);
        // A missing file is reported and changes nothing.
        assert_eq!(
            accept(vec![p("/definitely/not/here")]),
            vec![p("/definitely/not/here")]
        );
        assert_eq!(count.get(), 1);
        assert_eq!(take(), vec![me]);
        assert_eq!(count.get(), 2);
        assert!(waiting().is_empty());
        drop(watcher);
        take();
        assert_eq!(count.get(), 2, "an empty take is not a change");
    }
}
