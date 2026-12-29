// SPDX-License-Identifier: GPL-3.0-or-later

//! The path bar: the crumbs across the top of a pane, the folder someone
//! types, and the places they have already been.
//!
//! Same seam as [`crate::browse_view`] and [`crate::files_view`]: every
//! decision here is a value `cargo test` can check with no display, and the
//! widget renders it. Three things it decides.
//!
//! **What a path looks like when it does not fit.** A deep path has to lose
//! something, and the middle is what it loses — never the end. The last two or
//! three segments are the ones that tell a person where they are; the ones in
//! the middle are the ones they can already name. The root stays as well,
//! because it is the one place every path shares and the only jump that is
//! guaranteed to lead somewhere. What is folded away is *kept* in the value —
//! the widget can offer it as a menu — rather than thrown out, so "shorten the
//! bar" never means "make those folders unreachable".
//!
//! **What `~` means on a pane that is not this machine.** It means the home of
//! the account on *that* side, which only that side knows, so [`resolve`] is
//! given the pane's own home and never looks one up. `~alice` is refused
//! outright rather than guessed at: `/etc/passwd` describes this laptop, and a
//! guess of `/home/alice` is right often enough to be trusted and wrong exactly
//! on the servers where it matters — a host with `/var/www` homes, or a chroot.
//!
//! **What we resolve and what we hand on.** `.` and `..` are left in the path
//! we return. Collapsing them here is textual, and textual `..` is wrong the
//! moment a segment is a symlink — the reason [`crate::browse_view::parent_of`]
//! refuses to do anything cleverer than drop a segment. Both panes navigate
//! through a `realpath` ([`crate::local::realpath`], SFTP's REALPATH), so the
//! filesystem that owns the path is the thing that resolves it. Redundant
//! separators and a trailing slash *are* cleaned up, because those mean the
//! same directory under POSIX whatever the segments turn out to be.

use crate::browse_view::child_of;

/// How many crumbs a bar draws before it folds its middle away, the "…"
/// counting as one of them.
///
/// Five: root, an ellipsis and the last three, which is enough to read a
/// working directory (`…/www/releases/2026-09`) without the bar competing with
/// the pane for width. It is an argument at the call site rather than a
/// constant read inside, because a narrow window wants fewer — the widget can
/// measure and pass what fits, and the folding rule stays one rule.
pub const MAX_CRUMBS: usize = 5;

/// How many directories the history dropdown remembers, per pane.
///
/// Twelve: a menu somebody reads in one glance rather than scrolls, and more
/// than the two or three trees a session actually moves between. It is a ring
/// rather than a log because the value of the twentieth-oldest entry is nearly
/// nil and the cost of a menu nobody can scan is not.
pub const HISTORY_LIMIT: usize = 12;

/// One clickable folder in the bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// What the button says. The root is `/` rather than "Computer" or a host
    /// name: this bar draws remote paths as well as local ones, and a friendly
    /// name for the top of a machine we only speak SFTP to would be an
    /// invention.
    pub label: String,
    /// The absolute path to navigate to. Always the whole path, never the
    /// segment — a crumb the widget has to reassemble is the same walk written
    /// a second time, free to disagree with this one.
    pub path: String,
    /// The pane is here now. Drawn as where you are, not as somewhere to go.
    pub current: bool,
}

/// One item in the bar, in the order it is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Crumb {
    Place(Place),
    /// The middle that did not fit, shallowest first. One "…" button whose menu
    /// is these. It is a list and not a count because the whole point of
    /// folding rather than truncating is that those folders stay one click
    /// away.
    Elided(Vec<Place>),
}

/// Every folder on the way to `path`, root first, deepest last.
///
/// Repeated and trailing separators are dropped: they name the same directory,
/// and a bar with an empty crumb in it is a button that goes nowhere. A path
/// that is not absolute is read as though it were — every path a pane holds
/// came back from a `realpath` and is absolute, so rooting is the only harmless
/// reading of the accident.
#[must_use]
pub fn places(path: &str) -> Vec<Place> {
    // The root is always present, so there is always somewhere to click. A pane
    // with an empty path draws nothing anyway; a bar that *can* come back empty
    // is a way out that is sometimes missing.
    let mut out = vec![Place {
        label: "/".to_owned(),
        path: "/".to_owned(),
        current: true,
    }];
    let mut walked = String::new();
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        walked.push('/');
        walked.push_str(segment);
        out.push(Place {
            label: segment.to_owned(),
            path: walked.clone(),
            current: true,
        });
    }
    let last = out.len() - 1;
    for p in &mut out[..last] {
        p.current = false;
    }
    out
}

/// The bar for `path`, in at most `max` items.
///
/// `max` is clamped to three, the smallest bar that can still keep the two
/// crumbs it exists for — the root and where you are — with the ellipsis
/// between them. Below that the widget would have to drop one of those, and
/// both answers are worse than a bar that overflows by one button.
#[must_use]
pub fn trail(path: &str, max: usize) -> Vec<Crumb> {
    let mut all = places(path);
    let max = max.max(3);
    if all.len() <= max {
        return all.into_iter().map(Crumb::Place).collect();
    }
    // Root, the ellipsis, and the deepest `max - 2`. The ellipsis is counted
    // against the budget because it is a button the width of any other — a rule
    // that says "at most five" and then draws six has not been applied.
    let tail = all.split_off(all.len() - (max - 2));
    let root = all.remove(0);
    let mut out = Vec::with_capacity(max);
    out.push(Crumb::Place(root));
    out.push(Crumb::Elided(all));
    out.extend(tail.into_iter().map(Crumb::Place));
    out
}

/// Where a typed path leads.
///
/// A value rather than a `String` the caller has to sanity-check, so "the user
/// typed something we cannot act on" is a case the widget is forced to handle
/// instead of a path that quietly means "here".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// Hand this to the pane. Absolute, and possibly still containing `.` or
    /// `..` for the far side's `realpath` to resolve.
    Go(String),
    /// Nothing was typed. The dialog closes and the pane does not move — not an
    /// error, and not worth a message.
    Nowhere,
    Refused(Refusal),
}

/// Why a typed path is not a path we will follow.
///
/// An enum rather than a message, for the reason
/// [`crate::files_view::BadName`] is one: the sentence belongs with the rule,
/// not beside the entry box where it would be written twice and worded
/// differently the second time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `~alice`. Only the far side knows where another account's home is, and
    /// SFTP has no way to ask.
    OtherUsersHome,
    /// `~` on a pane that has not been told its own home yet — a remote pane
    /// before the server has answered.
    UnknownHome,
}

impl Refusal {
    /// What to show under the entry box.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Refusal::OtherUsersHome => {
                "Owlery will not guess where another account's home directory is. \
                 Type the full path."
            }
            Refusal::UnknownHome => "This side has not said where home is yet. Type the full path.",
        }
    }
}

/// Work out where "go to folder" (Ctrl+G) should take a pane.
///
/// `cwd` is where the pane is, and `home` is **this pane's** home — the local
/// home for the local pane, and for the remote pane the directory that server
/// resolved at connect. The two panes are peers and must never share one: a
/// remote pane handed `/home/alex` navigates to a path that is either missing
/// or somebody else's.
///
/// Surrounding whitespace is dropped, because a path arrives by paste at least
/// as often as by typing and a pasted one carries a newline or a space far more
/// often than a directory's name ends in one. A directory whose name really
/// does end in a space stays reachable: quote it, the way the shell it was
/// copied out of would.
#[must_use]
pub fn resolve(input: &str, cwd: &str, home: Option<&str>) -> Destination {
    let typed = unquote(input.trim());
    if typed.is_empty() {
        return Destination::Nowhere;
    }

    let joined = if typed == "~" || typed.starts_with("~/") {
        // An empty home is no home: joined naively, `~/Downloads` would become
        // the relative path `Downloads`, which is a different directory on
        // every server.
        let Some(home) = home.filter(|h| !h.is_empty()) else {
            return Destination::Refused(Refusal::UnknownHome);
        };
        let rest = typed[1..].trim_start_matches('/');
        if rest.is_empty() {
            home.to_owned()
        } else {
            child_of(home, rest)
        }
    } else if typed.starts_with('~') {
        return Destination::Refused(Refusal::OtherUsersHome);
    } else if typed.starts_with('/') {
        typed.to_owned()
    } else {
        // A pane's path always is absolute; falling back to the root rather
        // than passing a relative path on keeps a bug in the caller from
        // becoming a path the two sides resolve differently — sftp-server
        // resolves one against the login directory, `canonicalize` against the
        // process's working directory.
        let base = if cwd.starts_with('/') { cwd } else { "/" };
        child_of(base, typed)
    };

    Destination::Go(tidy(&joined))
}

/// Collapse runs of separators and drop a trailing one.
///
/// Only the parts of a path POSIX guarantees are redundant. `.` and `..` stay:
/// removing them is a claim about what the segments before them are, and that
/// claim is false through a symlink. The far side's `realpath` answers those.
fn tidy(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        out.push('/');
        out.push_str(segment);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

/// Strip one matched pair of surrounding quotes.
///
/// A path is copied out of a terminal as often as it is typed, and a shell
/// quotes anything with a space in it. Doing this also leaves people a way to
/// name a directory whose own name ends in a space, which the trim in
/// [`resolve`] would otherwise have taken away.
fn unquote(input: &str) -> &str {
    let mut chars = input.chars();
    match (chars.next(), chars.next_back()) {
        (Some(a), Some(b)) if a == b && (a == '"' || a == '\'') => chars.as_str(),
        _ => input,
    }
}

/// The directories a pane has been in, most recent first.
///
/// Per pane, and only for as long as the window is open. A history that
/// survived a restart would offer directories on a host that is no longer
/// connected — a menu whose entries mostly fail is worse than no menu, and the
/// place for somewhere worth keeping is a bookmark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct History {
    seen: Vec<String>,
    cap: usize,
}

impl Default for History {
    fn default() -> Self {
        History::new(HISTORY_LIMIT)
    }
}

impl History {
    /// A ring holding `cap` directories. A cap of zero remembers nothing, which
    /// is a working answer and not a special case.
    #[must_use]
    pub fn new(cap: usize) -> History {
        History {
            seen: Vec::new(),
            cap,
        }
    }

    /// Record that the pane landed in `path`. Returns whether the list changed,
    /// so a widget can skip rebuilding a menu nobody would see a difference in.
    ///
    /// A directory already known moves to the front rather than appearing
    /// twice: the list is *places*, and the same place twice would spend the
    /// cap on the one directory somebody keeps coming back to — which is
    /// precisely the directory a shortcut to it is least needed for.
    pub fn visit(&mut self, path: &str) -> bool {
        let path = tidy(path);
        if self.cap == 0 {
            return false;
        }
        if self.seen.first().is_some_and(|p| *p == path) {
            return false;
        }
        self.seen.retain(|p| *p != path);
        self.seen.insert(0, path);
        self.seen.truncate(self.cap);
        true
    }

    /// Everything remembered, most recent first.
    #[must_use]
    pub fn items(&self) -> &[String] {
        &self.seen
    }

    /// What the dropdown offers, given where the pane is now.
    ///
    /// Where it is now is left out. It is always the first entry — it was
    /// visited most recently — and a menu whose top item does nothing teaches
    /// people the menu does nothing.
    #[must_use]
    pub fn menu(&self, current: &str) -> Vec<String> {
        let current = tidy(current);
        self.seen
            .iter()
            .filter(|p| **p != current)
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(crumbs: &[Crumb]) -> Vec<String> {
        crumbs
            .iter()
            .map(|c| match c {
                Crumb::Place(p) => p.label.clone(),
                Crumb::Elided(hidden) => format!("…{}", hidden.len()),
            })
            .collect()
    }

    // ---- breadcrumbs --------------------------------------------------------

    #[test]
    fn every_crumb_carries_the_whole_path_it_leads_to() {
        // The bug this stops is a widget rebuilding the path out of the labels
        // it was handed, which is this walk written a second time and free to
        // disagree with it.
        let p = places("/srv/www/releases");
        assert_eq!(
            p.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
            ["/", "/srv", "/srv/www", "/srv/www/releases"]
        );
        assert_eq!(
            p.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(),
            ["/", "srv", "www", "releases"]
        );
    }

    #[test]
    fn the_root_is_a_crumb_of_its_own_and_the_only_one_at_the_top() {
        let p = places("/");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].path, "/");
        assert_eq!(p[0].label, "/");
        // At "/" the root is also where you are, so it must not be drawn as
        // somewhere to click away to.
        assert!(p[0].current);
    }

    #[test]
    fn only_the_deepest_crumb_is_the_current_one() {
        let p = places("/srv/www");
        assert_eq!(
            p.iter().map(|c| c.current).collect::<Vec<_>>(),
            [false, false, true]
        );
    }

    #[test]
    fn separators_that_mean_nothing_do_not_become_crumbs() {
        // A pasted path brings both of these along. An empty segment would draw
        // a button with no label that navigates to the directory above it —
        // twice.
        let expected = ["/", "/srv", "/srv/www"];
        for path in ["/srv/www", "/srv/www/", "/srv//www", "//srv///www//"] {
            let crumbs = places(path);
            let got: Vec<&str> = crumbs.iter().map(|c| c.path.as_str()).collect();
            assert_eq!(got, expected, "{path}");
        }
    }

    #[test]
    fn a_path_bar_always_has_somewhere_to_click() {
        // A pane with no path draws nothing at all, but a bar that *can* come
        // back empty is a way out that is sometimes missing. The root is a real
        // place on both sides, so it is the honest floor.
        for path in ["", "/", "//"] {
            let t = trail(path, MAX_CRUMBS);
            assert_eq!(labels(&t), ["/"], "{path:?}");
        }
    }

    #[test]
    fn a_short_path_is_drawn_whole() {
        assert_eq!(
            labels(&trail("/srv/www/releases", MAX_CRUMBS)),
            ["/", "srv", "www", "releases"]
        );
        // Exactly at the budget: nothing is folded, because folding five into
        // four-plus-an-ellipsis saves no width and costs a click.
        assert_eq!(
            labels(&trail("/a/b/c/d", 5)),
            ["/", "a", "b", "c", "d"],
            "five places in a budget of five"
        );
    }

    #[test]
    fn a_deep_path_loses_its_middle_and_never_its_end() {
        // The last segments are the ones that say where you are; the ones in
        // the middle are the ones you could already name. Truncating the tail
        // instead leaves a bar that reads the same for every directory in a
        // tree.
        let t = trail("/a/b/c/d/e/f/g", MAX_CRUMBS);
        assert_eq!(labels(&t), ["/", "…4", "e", "f", "g"]);
        // And the root survives: it is the one jump every path shares.
        assert!(matches!(&t[0], Crumb::Place(p) if p.path == "/"));
        assert!(matches!(&t[4], Crumb::Place(p) if p.path == "/a/b/c/d/e/f/g" && p.current));
    }

    #[test]
    fn what_is_folded_away_is_kept_rather_than_dropped() {
        // "Shorten the bar" must not quietly mean "make those folders
        // unreachable" — the ellipsis is a menu, so it needs the places.
        let t = trail("/a/b/c/d/e/f/g", MAX_CRUMBS);
        let Crumb::Elided(hidden) = &t[1] else {
            panic!("expected the middle to be folded: {t:?}");
        };
        assert_eq!(
            hidden.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(),
            ["/a", "/a/b", "/a/b/c", "/a/b/c/d"],
            "shallowest first, so the menu reads down the tree"
        );
        assert!(hidden.iter().all(|p| !p.current));
    }

    #[test]
    fn a_bar_never_draws_more_buttons_than_it_was_given_room_for() {
        // The ellipsis is a button the width of any other, so a rule that says
        // "at most five" and then draws six has not been applied.
        for depth in 0..30usize {
            let path: String = (0..depth).map(|i| format!("/d{i}")).collect();
            for max in 3..8usize {
                let t = trail(&path, max);
                assert!(t.len() <= max, "{depth} deep in {max}: {:?}", labels(&t));
            }
        }
    }

    #[test]
    fn the_narrowest_bar_still_keeps_the_root_and_where_you_are() {
        // Clamped rather than honoured: below three the widget would have to
        // drop one of the two crumbs the bar exists for, and overflowing by a
        // button is the better failure.
        let t = trail("/a/b/c/d/e", 1);
        assert_eq!(labels(&t), ["/", "…4", "e"]);
    }

    #[test]
    fn every_crumb_is_on_the_way_to_where_the_pane_is() {
        // A folded bar is still a set of ancestors. Getting the split off by
        // one would offer a sibling — a click that silently goes somewhere
        // else.
        let here = "/srv/www/releases/2026/09/02";
        for crumb in trail(here, MAX_CRUMBS) {
            let places = match crumb {
                Crumb::Place(p) => vec![p],
                Crumb::Elided(hidden) => hidden,
            };
            for p in places {
                assert!(here.starts_with(&p.path), "{} is not on the way", p.path);
            }
        }
    }

    // ---- go to folder -------------------------------------------------------

    fn go(input: &str, cwd: &str) -> Destination {
        resolve(input, cwd, Some("/home/u"))
    }

    #[test]
    fn an_absolute_path_is_taken_as_it_stands() {
        assert_eq!(
            go("/srv/www", "/home/u"),
            Destination::Go("/srv/www".to_owned())
        );
        assert_eq!(go("/", "/home/u"), Destination::Go("/".to_owned()));
    }

    #[test]
    fn a_relative_path_hangs_off_where_the_pane_is() {
        assert_eq!(
            go("releases", "/srv/www"),
            Destination::Go("/srv/www/releases".to_owned())
        );
        // The root is the one cwd where a naive join doubles the separator.
        assert_eq!(go("etc", "/"), Destination::Go("/etc".to_owned()));
    }

    #[test]
    fn typing_nothing_moves_nothing_and_is_not_an_error() {
        // The dialog just closes. A refusal here would scold somebody for
        // pressing Enter on an empty box, which is how a dialog is dismissed.
        assert_eq!(go("", "/srv"), Destination::Nowhere);
        assert_eq!(go("   ", "/srv"), Destination::Nowhere);
        assert_eq!(go("\"\"", "/srv"), Destination::Nowhere);
    }

    #[test]
    fn dot_dot_is_left_for_the_far_side_to_resolve() {
        // Collapsing it here is a claim about what the segment before it is,
        // and that claim is false through a symlink — the same reason
        // `browse_view::parent_of` will not do anything cleverer than drop a
        // segment. Both panes navigate through a realpath, which answers this
        // correctly and for the right filesystem.
        assert_eq!(
            go("..", "/srv/www"),
            Destination::Go("/srv/www/..".to_owned())
        );
        assert_eq!(
            go("../assets", "/srv/www"),
            Destination::Go("/srv/www/../assets".to_owned())
        );
        assert_eq!(go(".", "/srv"), Destination::Go("/srv/.".to_owned()));
        assert_eq!(
            go("/srv/www/../..", "/"),
            Destination::Go("/srv/www/../..".to_owned())
        );
    }

    #[test]
    fn redundant_separators_are_cleaned_up_because_posix_says_they_are_the_same() {
        // Unlike `..`, these mean the same directory whatever the segments turn
        // out to be — so cleaning them costs nothing, and it keeps a pasted
        // path from reaching the history as a second spelling of a place
        // already in it.
        assert_eq!(
            go("/srv//www/", "/"),
            Destination::Go("/srv/www".to_owned())
        );
        assert_eq!(go("//", "/srv"), Destination::Go("/".to_owned()));
        assert_eq!(
            go("www/", "/srv"),
            Destination::Go("/srv/www".to_owned()),
            "a trailing slash names the directory, not a child of it"
        );
    }

    #[test]
    fn tilde_means_this_panes_own_home_and_never_this_machines() {
        // The decision this test pins: `home` is supplied by the pane, so a
        // remote pane expands `~` to the account's home *on that server*.
        // Reading the local home here would send the remote pane to a path that
        // is either missing or somebody else's.
        assert_eq!(
            resolve("~", "/anywhere", Some("/var/www/vhosts/site")),
            Destination::Go("/var/www/vhosts/site".to_owned())
        );
        assert_eq!(
            resolve("~/logs", "/anywhere", Some("/var/www/vhosts/site")),
            Destination::Go("/var/www/vhosts/site/logs".to_owned())
        );
        // A home that is itself the root must not produce "//logs".
        assert_eq!(
            resolve("~/logs", "/anywhere", Some("/")),
            Destination::Go("/logs".to_owned())
        );
        assert_eq!(
            resolve("~/", "/anywhere", Some("/home/u")),
            Destination::Go("/home/u".to_owned())
        );
    }

    #[test]
    fn another_accounts_home_is_refused_rather_than_guessed() {
        // `/etc/passwd` describes this laptop, not the server, and SFTP has no
        // way to ask where alice lives. A guess of `/home/alice` would be right
        // often enough to be trusted and wrong exactly on the hosts that
        // matter.
        assert_eq!(
            go("~alice", "/srv"),
            Destination::Refused(Refusal::OtherUsersHome)
        );
        assert_eq!(
            go("~alice/public_html", "/srv"),
            Destination::Refused(Refusal::OtherUsersHome)
        );
    }

    #[test]
    fn a_pane_that_does_not_know_its_home_says_so_instead_of_borrowing_one() {
        assert_eq!(
            resolve("~", "/srv", None),
            Destination::Refused(Refusal::UnknownHome)
        );
        // An empty answer is not an answer: joined naively, "~/Downloads"
        // becomes the relative path "Downloads", which is a different directory
        // on every server.
        assert_eq!(
            resolve("~/Downloads", "/srv", Some("")),
            Destination::Refused(Refusal::UnknownHome)
        );
    }

    #[test]
    fn a_tilde_anywhere_but_the_front_is_part_of_a_name() {
        // `~` is legal in a file name and editors produce it constantly.
        assert_eq!(
            go("/srv/backup~", "/"),
            Destination::Go("/srv/backup~".to_owned())
        );
        assert_eq!(
            go("notes~", "/srv"),
            Destination::Go("/srv/notes~".to_owned())
        );
    }

    #[test]
    fn a_pasted_path_survives_the_whitespace_it_was_pasted_with() {
        assert_eq!(
            go("  /srv/www  ", "/"),
            Destination::Go("/srv/www".to_owned())
        );
        assert_eq!(
            go("/srv/www\n", "/"),
            Destination::Go("/srv/www".to_owned())
        );
    }

    #[test]
    fn quotes_come_off_and_are_the_way_to_name_a_folder_with_an_awkward_name() {
        // Copying out of a shell brings the quotes along. Honouring them also
        // gives back the directory whose name really does end in a space, which
        // the trim would otherwise have made unreachable by typing.
        assert_eq!(
            go("'/srv/my files'", "/"),
            Destination::Go("/srv/my files".to_owned())
        );
        assert_eq!(
            go("\"/srv/my files\"", "/"),
            Destination::Go("/srv/my files".to_owned())
        );
        assert_eq!(
            go("\"odd \"", "/srv"),
            Destination::Go("/srv/odd ".to_owned())
        );
        // One pair, and only a matched one: an apostrophe in a name is not a
        // quote to strip.
        assert_eq!(
            go("/srv/alice's", "/"),
            Destination::Go("/srv/alice's".to_owned())
        );
    }

    #[test]
    fn a_pane_with_a_nonsense_cwd_still_produces_an_absolute_path() {
        // Every pane path came back from a realpath, so this cannot happen —
        // but the alternative if it ever does is a relative path handed to a
        // transport, and the two sides resolve one differently: sftp-server
        // against the login directory, `canonicalize` against the process's
        // working directory.
        let Destination::Go(path) = resolve("www", "", None) else {
            panic!("expected somewhere to go");
        };
        assert!(path.starts_with('/'), "{path}");
    }

    #[test]
    fn every_answer_is_absolute_or_is_not_an_answer() {
        for input in ["x", "/x", "~", "~/x", "..", ".", "//x//", "~bob", "", "  "] {
            match resolve(input, "/srv", Some("/home/u")) {
                Destination::Go(p) => assert!(p.starts_with('/'), "{input} -> {p}"),
                Destination::Nowhere | Destination::Refused(_) => {}
            }
        }
    }

    #[test]
    fn each_refusal_has_its_own_sentence() {
        // Two refusals sharing one message is a user told to "type the full
        // path" without being told which half of what they typed was the
        // problem.
        for r in [Refusal::OtherUsersHome, Refusal::UnknownHome] {
            assert!(!r.message().is_empty());
        }
        assert_ne!(
            Refusal::OtherUsersHome.message(),
            Refusal::UnknownHome.message()
        );
    }

    // ---- history ------------------------------------------------------------

    #[test]
    fn history_is_most_recent_first() {
        let mut h = History::default();
        h.visit("/a");
        h.visit("/b");
        h.visit("/c");
        assert_eq!(h.items(), ["/c", "/b", "/a"]);
    }

    #[test]
    fn a_place_visited_twice_moves_up_instead_of_appearing_twice() {
        // Otherwise the directory somebody keeps returning to spends the whole
        // cap on itself, and pushes out the ones a shortcut is actually for.
        let mut h = History::default();
        for p in ["/a", "/b", "/a", "/c", "/a"] {
            h.visit(p);
        }
        assert_eq!(h.items(), ["/a", "/c", "/b"]);
    }

    #[test]
    fn two_spellings_of_a_directory_are_one_entry() {
        // A path clicked in the pane and the same one typed with a trailing
        // slash would otherwise both sit in the menu, looking like two places.
        let mut h = History::default();
        h.visit("/srv/www");
        h.visit("/srv/www/");
        h.visit("/srv//www");
        assert_eq!(h.items(), ["/srv/www"]);
    }

    #[test]
    fn landing_where_you_already_are_changes_nothing() {
        // A refresh re-navigates to the current directory; rebuilding the menu
        // for it would churn a popup that has not changed.
        let mut h = History::default();
        assert!(h.visit("/a"));
        assert!(!h.visit("/a"), "the same place again");
        assert!(!h.visit("/a/"), "and the same place spelled differently");
        assert!(h.visit("/b"));
    }

    #[test]
    fn the_oldest_place_falls_off_the_end() {
        let mut h = History::new(3);
        for p in ["/a", "/b", "/c", "/d"] {
            h.visit(p);
        }
        assert_eq!(h.items(), ["/d", "/c", "/b"]);
    }

    #[test]
    fn a_ring_that_remembers_nothing_is_not_a_special_case() {
        // Zero has to be a working cap rather than a panic waiting for whoever
        // wires the number to a setting.
        let mut h = History::new(0);
        assert!(!h.visit("/a"));
        assert!(h.is_empty());
        assert!(h.menu("/somewhere").is_empty());
    }

    #[test]
    fn the_menu_leaves_out_where_the_pane_already_is() {
        // It is always the first entry — it was visited most recently — and a
        // menu whose top item does nothing teaches people the menu does
        // nothing.
        let mut h = History::default();
        for p in ["/a", "/b", "/c"] {
            h.visit(p);
        }
        assert_eq!(h.menu("/c"), ["/b", "/a"]);
        // Including when the caller spells it with a trailing slash.
        assert_eq!(h.menu("/c/"), ["/b", "/a"]);
        // Somewhere never visited hides nothing.
        assert_eq!(h.menu("/elsewhere"), ["/c", "/b", "/a"]);
    }

    #[test]
    fn history_never_holds_more_than_the_default_cap() {
        let mut h = History::default();
        for i in 0..(HISTORY_LIMIT * 3) {
            h.visit(&format!("/d{i}"));
        }
        assert_eq!(h.items().len(), HISTORY_LIMIT);
        assert_eq!(h.items()[0], format!("/d{}", HISTORY_LIMIT * 3 - 1));
    }
}
