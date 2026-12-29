// SPDX-License-Identifier: GPL-3.0-or-later

//! Turning a directory listing into a pane, as data.
//!
//! Same seam as [`crate::hostkey_view`]: everything decided here — how a size
//! reads, which rows exist, what a permission bit means, where "up" goes — is
//! pure and tested without a display, and `window.rs` only renders it.
//!
//! Two things this module is deliberate about.
//!
//! **It never invents a column.** `Entry` carries a name, a length, a directory
//! flag and *maybe* a mode and a modification time. There is no MODIFIED column
//! here even though the first design had one, because SFTP's attributes are
//! optional and a column blank on half the servers is worse than a missing one:
//! it reads as "this file has no date" rather than "we did not look".
//!
//! That is a decision about a *column*, and it was never a decision not to
//! *read* the time. `Entry::modified` exists for `crate::compare`, which has to
//! say which side is newer; the listing already carried the number, and the
//! alternative was a second `stat` per file per pane. Drawing it is still a
//! separate question, and still answered no.
//!
//! **It treats world-writable as a finding, not a formatting detail.** The design
//! reserves `danger` for three things and a world-writable directory is one of
//! them. A pane that renders `drwxrwxrwx` in the same grey as
//! everything else has technically told the user and practically has not.

use owlery_transport::Entry;

/// The request carries its intent through the entire asynchronous listing.
/// Only a direct user step can start a synchronised step in the other pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Navigation {
    Open,
    FromHeader,
    Follow,
    /// Initial directory or a bookmark, which already specifies both sides.
    Load,
    Refresh,
}

impl Navigation {
    pub(crate) fn leads(self) -> bool {
        matches!(self, Self::Open | Self::FromHeader)
    }
}

/// Per pane. The id covers both successful listings and errors. A burst of
/// queue changes needs at most one additional refresh of the same directory.
#[derive(Default)]
pub(crate) struct Listings {
    latest: u64,
    pending: bool,
    refresh_again: bool,
    // Two steps can land on the faster side before the slower side answers.
    // The next relative step belongs under the pending destination.
    pub(crate) follow_target: Option<String>,
}

impl Listings {
    pub(crate) fn begin(&mut self, how: Navigation, target: &str) -> Option<u64> {
        if self.pending && how == Navigation::Refresh {
            self.refresh_again = true;
            return None;
        }
        self.latest = self.latest.wrapping_add(1);
        self.follow_target = (how == Navigation::Follow).then(|| target.to_owned());
        self.pending = true;
        Some(self.latest)
    }

    /// None for a stale reply, otherwise whether another refresh was requested.
    pub(crate) fn finish(&mut self, id: u64) -> Option<bool> {
        if !self.pending || id != self.latest {
            return None;
        }
        self.pending = false;
        self.follow_target = None;
        Some(std::mem::take(&mut self.refresh_again))
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::{Listings, Navigation::*};

    #[test]
    fn background_refresh_cannot_supersede_an_explicit_choice() {
        let mut listings = Listings::default();
        let first = listings.begin(Refresh, "/test").unwrap();
        let next = listings.begin(Open, "/test").unwrap();
        for _ in 0..100 {
            assert_eq!(listings.begin(Refresh, "/test"), None);
        }
        assert_eq!(listings.finish(first), None);
        assert_eq!(listings.finish(next), Some(true));
        assert_eq!(listings.finish(next), None);
        let last = listings.begin(Refresh, "/test").unwrap();
        assert_eq!(listings.finish(last), Some(false));
    }

    #[test]
    fn a_follow_never_bounces_and_a_failed_step_cannot_disable_the_next_one() {
        let mut listings = Listings::default();
        assert!(Open.leads() && FromHeader.leads());
        for how in [Follow, Refresh, Load] {
            assert!(!how.leads());
            let id = listings.begin(how, "/test").unwrap();
            assert_eq!(listings.finish(id), Some(false));
        }
        let id = listings.begin(Open, "/test").unwrap();
        assert_eq!(listings.finish(id), Some(false));
    }
}

/// One row in the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub kind: Kind,
    /// Human-readable size. `None` for directories: SFTP reports a directory's
    /// own inode size, which is a number about the filesystem and not about the
    /// contents — showing it invites the reading "this folder is 4 KB".
    pub size: Option<String>,
    /// `rwxr-xr-x`, or `None` when the server sent no permissions. Absence is a
    /// fact worth showing as blank rather than guessing at.
    pub mode: Option<String>,
    /// Anyone on that machine can write here. Rendered in `danger`.
    pub world_writable: bool,
}

/// What a row points at. `Parent` is the `..` row, which is navigation rather
/// than a listed entry — the transport strips `..` from listings, and this is
/// the UI putting its own way back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Parent,
    Dir,
    File,
}

/// A pane: where we are, and what is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// The absolute path the *server* resolved, never one we assembled.
    pub path: String,
    pub rows: Vec<Row>,
    /// What to say when there is nothing to show. `None` when there is.
    pub empty_note: Option<String>,
}

impl Listing {
    /// Build the pane for `path` from what the server returned.
    ///
    /// `entries` arrives already in [`owlery_transport::listing_order`] —
    /// directories first, then names — because that order is a property of
    /// every pane in the app and lives in the transport so it cannot be
    /// re-derived differently per view.
    #[must_use]
    pub fn of(path: &str, entries: &[Entry]) -> Listing {
        let mut rows = Vec::with_capacity(entries.len() + 1);
        if let Some(parent) = parent_of(path) {
            rows.push(Row {
                name: "..".to_owned(),
                kind: Kind::Parent,
                size: None,
                mode: None,
                world_writable: false,
            });
            debug_assert!(!parent.is_empty());
        }
        rows.extend(entries.iter().map(row_of));

        // Counts the real entries, not the `..` row: "empty" is a fact about
        // the directory, and a pane that says "1 item" when all it has is a way
        // out would be lying about the server.
        let empty_note = entries
            .is_empty()
            .then(|| "This directory is empty.".to_owned());

        Listing {
            path: path.to_owned(),
            rows,
            empty_note,
        }
    }
}

fn row_of(e: &Entry) -> Row {
    Row {
        name: e.name.clone(),
        kind: if e.is_dir { Kind::Dir } else { Kind::File },
        size: (!e.is_dir).then(|| human_size(e.len)),
        mode: e.mode.map(|m| permission_string(m, e.is_dir)),
        // Only the write bit, and only for others. Group-writable is normal on
        // plenty of well-run servers; world-writable is the one that means
        // anyone with a shell can replace what is there.
        world_writable: e.mode.is_some_and(|m| m & 0o002 != 0),
    }
}

/// Whether a row survives a filter typed into the pane.
///
/// Which row typing `typed` should jump to, if any.
///
/// **Prefix, not substring, and it selects rather than hides.** The pane used
/// to filter — `row_matches` did a case-insensitive *substring* test and every
/// row that failed it was removed from the list. That was changed from use: a
/// mistyped letter emptied the pane, and a list showing nothing gives you
/// nothing to correct against. Jumping keeps the directory on screen, so a
/// wrong letter is a wrong highlight instead of a wall.
///
/// Prefix follows from selecting rather than hiding. A substring test is right
/// when the answer is a *set* — "show me everything with release in it" — and
/// wrong when the answer is one row, because the row it lands on is then the
/// first one containing the letters anywhere, which is rarely the one the
/// person is spelling out. Prefix is also what Nemo, Explorer and Finder do,
/// which is where the reflex comes from.
///
/// The `..` row is never the answer. It is navigation, and Backspace already
/// goes up.
#[must_use]
pub fn jump_target(rows: &[Row], typed: &str) -> Option<usize> {
    let needle = typed.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    rows.iter()
        .position(|r| r.kind != Kind::Parent && r.name.to_lowercase().starts_with(&needle))
}

/// The parent of an absolute path, or `None` at the root.
///
/// Pure string work on a POSIX path, and it must stay that way: the remote
/// filesystem is not ours to resolve. Anything subtler than "drop the last
/// segment" — symlinks, `..` through a mount — is the server's job, and the
/// answer comes back from `Transport::realpath`.
#[must_use]
pub fn parent_of(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        // "/" or "" — already at the top.
        return None;
    }
    match trimmed.rsplit_once('/') {
        // "/etc" -> "/" , not "" , which would be a relative path meaning "here".
        Some(("", _)) => Some("/".to_owned()),
        Some((head, _)) => Some(head.to_owned()),
        None => None,
    }
}

/// The last segment of a path — the name a person would call the thing.
///
/// Lives here with `parent_of` and `child_of` because it is the same kind of
/// operation on the same kind of value: pure string work on a POSIX path that
/// belongs to somebody else's filesystem. It was written twice, in
/// `queue_view` and `history_view`, with one arm's difference between them.
#[must_use]
pub fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((_, name)) if !name.is_empty() => name.to_owned(),
        // "/" and "" have no last segment; the path is its own name.
        _ if trimmed.is_empty() => path.to_owned(),
        _ => trimmed.to_owned(),
    }
}

/// Append `name` to `path`. The result is handed to the server for resolution,
/// so this only has to be unambiguous, not canonical.
#[must_use]
pub fn child_of(path: &str, name: &str) -> String {
    if path.ends_with('/') {
        format!("{path}{name}")
    } else {
        format!("{path}/{name}")
    }
}

/// `rwxr-xr-x`, the spelling `ls -l` uses, minus the leading type character —
/// the pane already says what kind of thing a row is with its icon, and
/// repeating it costs a column inch for nothing.
///
/// setuid/setgid/sticky are folded in as `s`/`t` exactly as `ls` does, because a
/// permission string that silently drops them would be a permission string a
/// sysadmin cannot trust.
#[must_use]
pub fn permission_string(mode: u32, _is_dir: bool) -> String {
    const RWX: [(u32, char); 3] = [(0o4, 'r'), (0o2, 'w'), (0o1, 'x')];
    let mut out = String::with_capacity(9);
    for (shift, special, upper, lower) in [
        (6, 0o4000, 'S', 's'),
        (3, 0o2000, 'S', 's'),
        (0, 0o1000, 'T', 't'),
    ] {
        let bits = (mode >> shift) & 0o7;
        for (bit, ch) in RWX {
            if bit == 0o1 && mode & special != 0 {
                out.push(if bits & 0o1 == 0 { upper } else { lower });
            } else if bits & bit != 0 {
                out.push(ch);
            } else {
                out.push('-');
            }
        }
    }
    out
}

/// Up to `max` file names, then "and 4 more".
///
/// Named files, not a bare count: "3 failed" is a number to shrug at, while
/// seeing `index.html` in the list is a chance to notice which three. Capped
/// because a hundred names is a wall and the count carries the rest.
///
/// Here rather than in whichever module needed it first, next to [`basename`]
/// and [`human_size`], because three screens now say this and the phrasing has
/// to be one phrasing — `files_view` asks it about a delete, `queue_view` about
/// a run that ended badly.
#[must_use]
pub fn name_sample(paths: &[String], max: usize) -> String {
    let names: Vec<String> = paths
        .iter()
        .take(max)
        .map(|p| printable(&basename(p)))
        .collect();
    if paths.len() > max {
        format!("{} and {} more", names.join(", "), paths.len() - max)
    } else {
        names.join(", ")
    }
}

/// A file name as it may appear inside a sentence: control characters and
/// text-direction overrides written as visible escapes.
///
/// Names come from servers, and a sentence that names a file is a claim about
/// which file. A newline in one could add a fake line (`x.txt\n\nFrom your
/// Trash.`) to a delete confirmation, and U+202E could make `gpj.exe` read as
/// `exe.jpg`. Everything else is left exactly as it is, so an ordinary name
/// in any script reads as itself.
#[must_use]
pub fn printable(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        let bidi = matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        if c.is_control() || bidi {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// A size a person can read at a glance.
///
/// Powers of 1024 with the SI-ish short names people actually recognise, one
/// decimal below 10 so "1.4 MB" and "9.8 MB" stay distinguishable while
/// "412 MB" does not carry a meaningless ".0". Bytes are never abbreviated:
/// under a kilobyte the exact number is both short and more informative.
#[must_use]
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    // Promote *after* rounding, not before. 1 MiB − 1 byte is 1023.999 KB, which
    // does not trip the loop but prints as "1024 KB" — a unit that reads as
    // wrong even though the arithmetic is right. Likewise 9.96 MB rounds to
    // "10.0 MB", which breaks the no-decimal-above-ten rule on the way past.
    let rounded = if value < 9.95 {
        (value * 10.0).round() / 10.0
    } else {
        value.round()
    };
    let (value, unit) = if rounded >= 1024.0 && unit + 1 < UNITS.len() {
        (rounded / 1024.0, unit + 1)
    } else {
        (rounded, unit)
    };
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool, len: u64, mode: Option<u32>) -> Entry {
        Entry {
            name: name.to_owned(),
            len,
            is_dir,
            mode,
            // No time here on purpose: this module draws no MODIFIED column, so
            // a fixture that carried one would suggest it had a say in what a
            // row looks like. Comparing times is `compare`'s job.
            modified: None,
        }
    }

    // ---- what the pane shows, and what it refuses to ------------------------

    #[test]
    fn a_listing_gets_a_way_back_unless_it_is_the_root() {
        let l = Listing::of("/srv/releases", &[]);
        assert_eq!(l.rows[0].kind, Kind::Parent);
        assert_eq!(l.rows[0].name, "..");

        // At "/" there is nowhere up to go, and offering a row that does
        // nothing is worse than offering none.
        assert!(Listing::of("/", &[])
            .rows
            .iter()
            .all(|r| r.kind != Kind::Parent));
    }

    #[test]
    fn an_empty_directory_says_so_and_does_not_count_its_own_exit() {
        let l = Listing::of("/srv/empty", &[]);
        assert_eq!(l.empty_note.as_deref(), Some("This directory is empty."));
        // The `..` row exists but must not make the directory look non-empty.
        assert_eq!(l.rows.len(), 1);
        assert_eq!(l.rows[0].kind, Kind::Parent);

        let l = Listing::of("/srv", &[entry("app.js", false, 10, None)]);
        assert_eq!(l.empty_note, None);
    }

    #[test]
    fn directories_carry_no_size() {
        // SFTP reports a directory's own inode size. Showing it reads as "this
        // folder contains 4 KB", which is never what it means.
        let l = Listing::of("/srv", &[entry("assets", true, 4096, None)]);
        let assets = l.rows.iter().find(|r| r.name == "assets").expect("row");
        assert_eq!(assets.size, None);
        assert_eq!(assets.kind, Kind::Dir);
    }

    #[test]
    fn a_missing_mode_stays_missing() {
        // SFTP makes most attributes optional. Absence is a fact to render as
        // blank, never to fill in with a plausible default.
        let l = Listing::of("/srv", &[entry("app.js", false, 10, None)]);
        assert_eq!(l.rows.last().expect("row").mode, None);
    }

    #[test]
    fn world_writable_is_flagged_and_group_writable_is_not() {
        let rows = |mode| {
            Listing::of("/srv", &[entry("x", true, 0, Some(mode))])
                .rows
                .pop()
                .expect("row")
        };
        assert!(rows(0o777).world_writable, "drwxrwxrwx is the alarm case");
        assert!(rows(0o1777).world_writable, "sticky does not make it safe");
        // Plenty of well-run servers are group-writable on purpose; flagging it
        // would spend the danger colour on the normal case.
        assert!(!rows(0o775).world_writable);
        assert!(!rows(0o755).world_writable);
    }

    // ---- permission strings -------------------------------------------------

    #[test]
    fn permission_strings_match_ls() {
        assert_eq!(permission_string(0o755, true), "rwxr-xr-x");
        assert_eq!(permission_string(0o644, false), "rw-r--r--");
        assert_eq!(permission_string(0o600, false), "rw-------");
        assert_eq!(permission_string(0o777, true), "rwxrwxrwx");
        assert_eq!(permission_string(0o000, false), "---------");
    }

    #[test]
    fn special_bits_are_not_silently_dropped() {
        // A sysadmin reading a permission column needs these; folding them away
        // would make the column quietly wrong exactly where it matters.
        assert_eq!(permission_string(0o4755, false), "rwsr-xr-x");
        assert_eq!(
            permission_string(0o4655, false),
            "rwSr-xr-x",
            "setuid, no exec"
        );
        assert_eq!(permission_string(0o2755, false), "rwxr-sr-x");
        assert_eq!(permission_string(0o1777, true), "rwxrwxrwt", "sticky /tmp");
        assert_eq!(permission_string(0o1666, true), "rw-rw-rwT");
    }

    #[test]
    fn a_basename_is_the_last_segment_or_the_path_itself() {
        assert_eq!(basename("/srv/www/app.js"), "app.js");
        assert_eq!(basename("app.js"), "app.js");
        // A trailing slash names the directory, not nothing.
        assert_eq!(basename("/srv/www/"), "www");
        // No last segment to take.
        assert_eq!(basename("/"), "/");
        assert_eq!(basename(""), "");
    }

    // ---- filtering ----------------------------------------------------------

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
    fn typing_nothing_jumps_nowhere() {
        let rows = [row("..", Kind::Parent), row("app.js", Kind::File)];
        assert_eq!(jump_target(&rows, ""), None);
        assert_eq!(jump_target(&rows, "   "), None);
    }

    #[test]
    fn typing_lands_on_the_first_name_that_starts_with_it() {
        let rows = [
            row("..", Kind::Parent),
            row("Documentaries", Kind::Dir),
            row("Movies", Kind::Dir),
            row("Music", Kind::Dir),
        ];
        assert_eq!(jump_target(&rows, "M"), Some(2), "first M, not the last");
        assert_eq!(jump_target(&rows, "mu"), Some(3));
        assert_eq!(jump_target(&rows, "MOV"), Some(2), "case is ignored");
    }

    #[test]
    fn typing_does_not_land_in_the_middle_of_a_name() {
        // The difference from the substring filter this replaced. "release"
        // used to match `2024-03-release-notes.md`; as a jump it must not,
        // because the row a jump lands on is the one the person is spelling
        // out, and nobody spells a name starting from its middle.
        let rows = [row("2024-03-release-notes.md", Kind::File)];
        assert_eq!(jump_target(&rows, "release"), None);
        assert_eq!(jump_target(&rows, "2024"), Some(0));
    }

    #[test]
    fn nothing_matching_is_no_jump_rather_than_an_empty_pane() {
        // The whole reason this is a jump and not a filter. A letter that
        // matches nothing leaves the listing alone; the caller says so in the
        // status line and Backspace takes the letter back.
        let rows = [row("..", Kind::Parent), row("Movies", Kind::Dir)];
        assert_eq!(jump_target(&rows, "z"), None);
    }

    #[test]
    fn the_way_up_is_never_the_answer() {
        // Backspace goes up; typing dots should not.
        let rows = [row("..", Kind::Parent)];
        assert_eq!(jump_target(&rows, "."), None);
        assert_eq!(jump_target(&rows, ".."), None);
    }

    // ---- paths --------------------------------------------------------------

    #[test]
    fn parent_stops_at_the_root_rather_than_producing_a_relative_path() {
        assert_eq!(parent_of("/srv/www/releases").as_deref(), Some("/srv/www"));
        // The one that bites: naive rsplit gives "", which means "here" and
        // would send the pane sideways instead of up.
        assert_eq!(parent_of("/etc").as_deref(), Some("/"));
        assert_eq!(parent_of("/"), None);
        assert_eq!(parent_of(""), None);
        // A trailing slash is the same directory, so it must give the same parent.
        assert_eq!(parent_of("/srv/www/"), parent_of("/srv/www"));
    }

    #[test]
    fn child_never_doubles_a_separator() {
        assert_eq!(child_of("/srv", "www"), "/srv/www");
        assert_eq!(child_of("/", "etc"), "/etc");
        assert_eq!(child_of("/srv/", "www"), "/srv/www");
    }

    #[test]
    fn walking_down_then_up_returns_where_it_started() {
        for start in ["/", "/srv", "/srv/www/releases"] {
            let down = child_of(start, "assets");
            assert_eq!(
                parent_of(&down).as_deref(),
                Some(start),
                "round trip through {start}"
            );
        }
    }

    // ---- sizes --------------------------------------------------------------

    #[test]
    fn sizes_read_the_way_a_person_would_say_them() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(4096), "4.0 KB");
        // The rig's app.js, so the number in the pane can be checked by hand.
        assert_eq!(human_size(2_400_000), "2.3 MB");
        assert_eq!(human_size(10 * 1024 * 1024), "10 MB");
        assert_eq!(human_size(432 * 1024 * 1024), "432 MB");
    }

    #[test]
    fn a_size_never_prints_a_unit_it_should_have_grown_out_of() {
        // 1 MiB − 1 byte is 1023.999 KB: it does not trip the promotion loop,
        // and printed "1024 KB", a number that reads as a mistake even though
        // the arithmetic was right.
        assert_eq!(human_size(1024 * 1024 - 1), "1.0 MB");
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        // And rounding must not push a value past ten while it still carries a
        // decimal: 9.96 MB printed "10.0 MB".
        assert_eq!(human_size(10_444_000), "10 MB");
        // Every size, no unit ever printing 1024 of itself.
        let mut n = 1u64;
        while n < u64::MAX / 3 {
            let said = human_size(n);
            assert!(!said.starts_with("1024 "), "{n} -> {said}");
            n = n.saturating_mul(3);
        }
    }

    #[test]
    fn sizes_never_run_out_of_units() {
        // Saturating at PB rather than indexing past the end: a bogus length
        // from a server must not be able to panic a pane.
        let huge = human_size(u64::MAX);
        assert!(huge.ends_with(" PB"), "{huge}");
    }

    #[test]
    fn the_decimal_place_only_appears_where_it_distinguishes_anything() {
        assert_eq!(human_size(1_500_000), "1.4 MB");
        assert_eq!(human_size(9_999_999), "9.5 MB");
        // Above 10 the tenth is noise, and ".0" on a round number reads as
        // false precision.
        assert!(!human_size(100 * 1024 * 1024).contains('.'));
    }
}
