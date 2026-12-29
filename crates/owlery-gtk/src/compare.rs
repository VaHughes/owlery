// SPDX-License-Identifier: GPL-3.0-or-later

//! Comparing what is in the two panes, as data.
//!
//! Same seam as [`crate::browse_view`]: what a name's verdict *is* gets decided
//! here, pure and tested with no display, and the pane only paints it. A `match`
//! on [`Verdict`] in widget code has escaped from the wrong side of that seam.
//!
//! Three things this module is deliberate about.
//!
//! **"We cannot tell" is a verdict, not a shade of "the same".** SFTP's
//! attributes are optional and plenty of servers send no modification time, so
//! two files of one size may be a match or may be a month apart with no way from
//! here to know which. That is [`Verdict::Unknown`], and it exists so the pane
//! can say *we did not learn enough* rather than draw the same reassuring mark
//! it draws for a proven match. Collapsing the two would make the feature's one
//! failure mode invisible, which for a tool whose pitch is "it never eats your
//! work" is the wrong direction to fail in.
//!
//! **[`Verdict::Same`] is rsync's quick check, not a proof.** Same size, same
//! second, therefore probably the same bytes. Proving it needs both files read
//! end to end, which for the remote side means downloading everything you were
//! trying to avoid downloading. The cheap check is worth having as long as
//! nothing downstream treats it as a hash — it is a hint about what to transfer,
//! never a licence to skip one the user asked for.
//!
//! **Names match case-sensitively.** Both sides are POSIX filesystems where
//! `README` and `Readme` are two files that can sit in one directory, so a
//! case-insensitive match would pair two files that both genuinely exist and
//! then announce that one is newer than a file it has no relationship with. The
//! wrong choice fails asymmetrically: matching exactly can only ever *miss* a
//! pair on a case-insensitive server (the row says "only on this side", which is
//! visibly incomplete and harmless), while matching loosely mislabels two
//! distinct files as one, and that answer feeds a transfer. Take the error you
//! can see.

use std::collections::BTreeMap;

use owlery_transport::Entry;

/// What we can honestly say about one name across the two panes.
///
/// Deliberately answers from the point of view of *one* side — "here" is
/// whichever listing was passed first — because that is what a pane needs to
/// mark its own rows. The other pane's answers are [`Comparison::flipped`],
/// derived rather than computed a second time, so the two can never disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Only this side has it. The other pane has no such row at all.
    OnlyHere,
    /// Only the other side has it.
    OnlyThere,
    /// Both sides have a *directory* of this name. Nothing further is claimed:
    /// a directory's length is its own inode's size, which says nothing about
    /// the contents, and its mtime moves when entries are added or removed on
    /// some servers and not others. What is inside is a comparison one level
    /// down, made when the user goes there.
    BothDirectories,
    /// One side's file is the other side's directory. Not a which-is-newer
    /// question at all — it is the one row where acting on the comparison
    /// without looking would replace a folder with a file.
    KindClash,
    /// Same size, same modification second. As alike as a listing can show.
    Same,
    /// This side was modified later.
    Newer,
    /// The other side was modified later.
    Older,
    /// They differ — the sizes say so — but nothing says which way. Either the
    /// times are absent or they are the same second.
    Differs,
    /// They *might* match: same size, and at least one side sent no time. Not
    /// [`Verdict::Same`]. The pane must say so rather than imply a match it was
    /// never told about.
    Unknown,
}

impl Verdict {
    /// The same verdict as the other pane sees it.
    ///
    /// Only the four directional answers move; "we cannot tell" and "they
    /// differ" are symmetric statements about a pair, and mirroring them would
    /// The short mark a row wears, or `None` for the rows worth saying nothing
    /// about.
    ///
    /// [`Verdict::Same`] and [`Verdict::BothDirectories`] are silent on
    /// purpose. In a directory that is mostly in step, tagging every matching
    /// row buries the three that are not — and finding those is the entire
    /// reason to turn comparison on. The toggle itself is what says the
    /// comparison is running; an untagged row means "nothing to report", and
    /// there is no state where it could be confused with "not compared".
    #[must_use]
    pub const fn tag(self) -> Option<&'static str> {
        match self {
            Verdict::Same | Verdict::BothDirectories => None,
            Verdict::OnlyHere => Some("only here"),
            Verdict::OnlyThere => Some("only there"),
            Verdict::KindClash => Some("file vs folder"),
            Verdict::Newer => Some("newer"),
            Verdict::Older => Some("older"),
            Verdict::Differs => Some("differs"),
            // Said in words, because the honest answer is the whole point: a
            // row nobody could judge must not look like a row that matched.
            Verdict::Unknown => Some("can't tell"),
        }
    }

    /// The style class for a tagged row.
    ///
    /// Deliberately **never `danger` or `ok`**. `docs/ARCHITECTURE.md` reserves those for
    /// three things — a world-writable entry, the host-key alarm, and a
    /// failure — and a comparison is none of them: it is information about two
    /// listings, not a warning about an act. Spending the alarm colour here
    /// would mean that on the day a host key really does change, the screen
    /// already looked like that.
    #[must_use]
    pub const fn css_class(self) -> &'static str {
        match self {
            // The rows that change what you would do next.
            Verdict::KindClash | Verdict::Newer | Verdict::Older | Verdict::Unknown => {
                "mark-notable"
            }
            _ => "mark-quiet",
        }
    }

    /// be inventing a difference between two panes that are peers.
    #[must_use]
    pub fn flipped(self) -> Verdict {
        match self {
            Verdict::OnlyHere => Verdict::OnlyThere,
            Verdict::OnlyThere => Verdict::OnlyHere,
            Verdict::Newer => Verdict::Older,
            Verdict::Older => Verdict::Newer,
            other => other,
        }
    }

    /// Whether this row is worth marking at all.
    ///
    /// [`Verdict::Same`] is the only quiet answer. `Unknown` is *not* quiet:
    /// "we could not tell" is exactly the row a user wants pointed out, and a
    /// comparison that hid it would look like a clean sweep of a directory it
    /// had barely read.
    #[must_use]
    pub fn is_notable(self) -> bool {
        !matches!(self, Verdict::Same | Verdict::BothDirectories)
    }
}

/// Two listings, compared name by name.
///
/// Keyed by name rather than returned as a list, because the pane already has
/// its rows in [`owlery_transport::listing_order`] and needs a verdict *per
/// row*. Handing back a second ordering would be this module inventing a sort
/// that the transport already owns — and the one the pane then had to reconcile
/// with its own.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Comparison(BTreeMap<String, Verdict>);

impl Comparison {
    /// Compare `here` against `there`.
    ///
    /// Neither listing needs sorting first and neither is treated as the
    /// authority: the panes are peers, and the only asymmetry is which one the
    /// answers are phrased from.
    #[must_use]
    pub fn of(here: &[Entry], there: &[Entry]) -> Comparison {
        let other: BTreeMap<&str, &Entry> = there.iter().map(|e| (e.name.as_str(), e)).collect();

        let mut rows: BTreeMap<String, Verdict> = here
            .iter()
            .map(|e| {
                let verdict = match other.get(e.name.as_str()) {
                    Some(t) => verdict_of(e, t),
                    None => Verdict::OnlyHere,
                };
                (e.name.clone(), verdict)
            })
            .collect();

        // Everything the other side has that we never visited above. Done as a
        // second pass rather than by walking a merged key set so that the
        // pairing above reads as one thing; the cost is one extra lookup per
        // remote-only name.
        for e in there {
            rows.entry(e.name.clone()).or_insert(Verdict::OnlyThere);
        }

        Comparison(rows)
    }

    /// The verdict for one row.
    ///
    /// `None` means the name was in neither listing — which is a caller asking
    /// about a row this comparison never saw (a stale pane, or the `..` row),
    /// not an inability to judge. Answering [`Verdict::Unknown`] there would
    /// blur a bug into a legitimate result.
    #[must_use]
    pub fn verdict(&self, name: &str) -> Option<Verdict> {
        self.0.get(name).copied()
    }

    /// Every name in either listing, in name order.
    pub fn rows(&self) -> impl Iterator<Item = (&str, Verdict)> {
        self.0.iter().map(|(name, v)| (name.as_str(), *v))
    }

    /// This comparison as the *other* pane sees it.
    ///
    /// The other pane gets its marks from here rather than from a second
    /// `Comparison::of` with the arguments swapped. Two panes are peers
    /// (`docs/ARCHITECTURE.md` invariant 6), and two independent passes over listings that
    /// were fetched at slightly different moments is how they would come to
    /// disagree about a file — one pane saying "newer", the other saying
    /// "only here".
    #[must_use]
    pub fn flipped(&self) -> Comparison {
        Comparison(
            self.0
                .iter()
                .map(|(name, v)| (name.clone(), v.flipped()))
                .collect(),
        )
    }
}

fn verdict_of(here: &Entry, there: &Entry) -> Verdict {
    match (here.is_dir, there.is_dir) {
        (true, true) => Verdict::BothDirectories,
        (false, false) => files(here, there),
        _ => Verdict::KindClash,
    }
}

/// Two files of the same name, judged on the two facts a listing carries.
///
/// The time wins over the size where both are known, because "which one did
/// someone change last" is the question the user is asking. A size difference
/// with no usable time still proves they are not identical, which is worth
/// saying even when the direction is not available — [`Verdict::Differs`] is
/// that partial answer rather than a shrug.
///
/// Times are compared for exact equality of the second. A tolerance window was
/// considered and left out: a filesystem with two-second granularity (FAT, and
/// so most USB sticks) would want one, but a silent window turns a file edited
/// within it into "the same" — the failure this module exists to avoid — so if
/// it is ever wanted it belongs in settings, visible, and not baked in here.
fn files(here: &Entry, there: &Entry) -> Verdict {
    let same_size = here.len == there.len;
    match (here.modified, there.modified) {
        (Some(h), Some(t)) if h > t => Verdict::Newer,
        (Some(h), Some(t)) if h < t => Verdict::Older,
        (Some(_), Some(_)) if same_size => Verdict::Same,
        (Some(_), Some(_)) => Verdict::Differs,
        _ if !same_size => Verdict::Differs,
        _ => Verdict::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rows_worth_nothing_are_marked_with_nothing() {
        // A directory mostly in step would otherwise wear a tag on every row,
        // burying the three that differ — which is the only reason to turn the
        // comparison on at all.
        assert_eq!(Verdict::Same.tag(), None);
        assert_eq!(Verdict::BothDirectories.tag(), None);
        for v in [
            Verdict::OnlyHere,
            Verdict::OnlyThere,
            Verdict::KindClash,
            Verdict::Newer,
            Verdict::Older,
            Verdict::Differs,
            Verdict::Unknown,
        ] {
            assert!(v.tag().is_some(), "{v:?} should say something");
        }
    }

    #[test]
    fn a_row_nobody_could_judge_does_not_look_like_one_that_matched() {
        // The distinction the whole module exists to keep: absent times mean
        // "we could not tell", never "the same".
        assert_eq!(Verdict::Unknown.tag(), Some("can't tell"));
        assert_ne!(Verdict::Unknown.tag(), Verdict::Same.tag());
        assert!(Verdict::Unknown.is_notable());
    }

    #[test]
    fn a_comparison_never_wears_the_alarm_colours() {
        // danger and ok are reserved for a world-writable entry, the host-key
        // alarm and a failure. A comparison is information about two listings,
        // not a warning about an act — and spending the alarm colour here means
        // that on the day a key really does change, the screen already looked
        // like that.
        for v in [
            Verdict::OnlyHere,
            Verdict::OnlyThere,
            Verdict::BothDirectories,
            Verdict::KindClash,
            Verdict::Same,
            Verdict::Newer,
            Verdict::Older,
            Verdict::Differs,
            Verdict::Unknown,
        ] {
            let class = v.css_class();
            assert!(
                !class.contains("danger") && !class.contains("ok"),
                "{v:?} wears {class}"
            );
        }
    }

    fn file(name: &str, len: u64, modified: Option<i64>) -> Entry {
        Entry {
            name: name.to_owned(),
            len,
            is_dir: false,
            mode: None,
            modified,
        }
    }

    fn dir(name: &str, len: u64, modified: Option<i64>) -> Entry {
        Entry {
            name: name.to_owned(),
            len,
            is_dir: true,
            mode: None,
            modified,
        }
    }

    fn verdict(here: &[Entry], there: &[Entry], name: &str) -> Verdict {
        Comparison::of(here, there)
            .verdict(name)
            .expect("the name was in one of the listings")
    }

    // ---- what a missing time may and may not be read as ---------------------

    // The bug this exists to prevent: a server that sends no mtime — which is
    // allowed, and common — making every same-sized file look like a proven
    // match. That is the one wrong answer that would quietly talk someone out
    // of a transfer they needed.
    #[test]
    fn a_missing_time_is_not_evidence_that_two_files_are_the_same() {
        let named = [file("app.js", 900, None)];
        let dated = [file("app.js", 900, Some(1_700_000_000))];

        assert_eq!(verdict(&named, &dated, "app.js"), Verdict::Unknown);
        assert_eq!(verdict(&dated, &named, "app.js"), Verdict::Unknown);
        assert_eq!(verdict(&named, &named, "app.js"), Verdict::Unknown);
    }

    // A size difference is proof of a difference on its own. Degrading the
    // whole row to "we cannot tell" because the times were missing would throw
    // away the half of the answer we do have.
    #[test]
    fn a_size_difference_still_counts_when_no_time_was_sent() {
        let here = [file("dump.sql", 4_000, None)];
        let there = [file("dump.sql", 9_000, None)];
        assert_eq!(verdict(&here, &there, "dump.sql"), Verdict::Differs);
    }

    // Same second, different size: they differ, and nothing says which way.
    // Reporting Newer/Older off a tie-break would be inventing a direction.
    #[test]
    fn one_second_shared_by_two_different_files_gives_no_direction() {
        let t = Some(1_700_000_000);
        let here = [file("index.html", 120, t)];
        let there = [file("index.html", 340, t)];
        assert_eq!(verdict(&here, &there, "index.html"), Verdict::Differs);
    }

    #[test]
    fn same_size_and_same_second_is_as_equal_as_a_listing_can_show() {
        let t = Some(1_700_000_000);
        let here = [file("logo.svg", 2_048, t)];
        let there = [file("logo.svg", 2_048, t)];
        assert_eq!(verdict(&here, &there, "logo.svg"), Verdict::Same);
    }

    #[test]
    fn the_later_second_is_the_newer_side() {
        let here = [file("notes.md", 10, Some(1_700_000_001))];
        let there = [file("notes.md", 10, Some(1_700_000_000))];
        assert_eq!(verdict(&here, &there, "notes.md"), Verdict::Newer);
        assert_eq!(verdict(&there, &here, "notes.md"), Verdict::Older);
    }

    // The epoch is a date, not a way of saying "no date". The transport keeps
    // the two apart (`Option`), and a comparison that treated `Some(0)` as
    // absent would report a real 1970 timestamp as unreadable — and, worse,
    // would tempt someone to "fix" a `None` by defaulting it to zero.
    #[test]
    fn a_file_stamped_at_the_epoch_still_has_a_time() {
        let epoch = [file("ancient.tar", 5, Some(0))];
        let undated = [file("ancient.tar", 5, None)];
        assert_eq!(
            verdict(&epoch, &epoch.clone(), "ancient.tar"),
            Verdict::Same
        );
        assert_eq!(verdict(&epoch, &undated, "ancient.tar"), Verdict::Unknown);
        assert_eq!(
            verdict(&epoch, &[file("ancient.tar", 5, Some(1))], "ancient.tar"),
            Verdict::Older
        );
    }

    // ---- directories --------------------------------------------------------

    // A directory's `len` is its own inode's size — 4096 on one filesystem, 68
    // on another, and never anything about the contents. Comparing it would
    // mark most matching folders as different, which is the sort of noise that
    // gets a whole feature switched off.
    #[test]
    fn a_directory_is_never_judged_by_its_size_or_its_time() {
        let here = [dir("uploads", 4_096, Some(1_700_000_000))];
        let there = [dir("uploads", 68, Some(1_600_000_000))];
        assert_eq!(verdict(&here, &there, "uploads"), Verdict::BothDirectories);
        assert_eq!(verdict(&there, &here, "uploads"), Verdict::BothDirectories);
    }

    // Same name, different kind. Answering "newer" here would be inviting the
    // one transfer that replaces a folder with a file.
    #[test]
    fn a_file_facing_a_directory_is_not_a_newer_or_older_question() {
        let here = [file("build", 12, Some(1_700_000_000))];
        let there = [dir("build", 4_096, Some(1_600_000_000))];
        assert_eq!(verdict(&here, &there, "build"), Verdict::KindClash);
        assert_eq!(verdict(&there, &here, "build"), Verdict::KindClash);
    }

    // ---- names ---------------------------------------------------------------

    #[test]
    fn a_name_on_one_side_only_says_which_side() {
        let here = [file("local-only.txt", 1, None)];
        let there = [file("remote-only.txt", 1, None)];
        let c = Comparison::of(&here, &there);
        assert_eq!(c.verdict("local-only.txt"), Some(Verdict::OnlyHere));
        assert_eq!(c.verdict("remote-only.txt"), Some(Verdict::OnlyThere));
    }

    // Case-sensitive on purpose (see the module docs). Two files that both
    // exist must not be paired: the loose match would report `README` as
    // "newer than" a `readme` it has nothing to do with, and that answer is
    // one keystroke from an overwrite.
    #[test]
    fn names_differing_only_in_case_are_two_different_files() {
        let here = [file("README", 100, Some(1_700_000_000))];
        let there = [file("readme", 100, Some(1_600_000_000))];
        let c = Comparison::of(&here, &there);
        assert_eq!(c.verdict("README"), Some(Verdict::OnlyHere));
        assert_eq!(c.verdict("readme"), Some(Verdict::OnlyThere));
    }

    // A row the comparison never saw is a caller's mistake, not a verdict.
    // Returning Unknown for it would hide a stale pane behind a legitimate
    // answer.
    #[test]
    fn a_name_in_neither_listing_has_no_verdict_at_all() {
        let c = Comparison::of(&[file("a", 1, None)], &[file("b", 1, None)]);
        assert_eq!(c.verdict("c"), None);
        assert_eq!(c.verdict(".."), None);
    }

    #[test]
    fn every_name_from_both_sides_appears_exactly_once() {
        let here = [file("shared", 1, None), file("here", 1, None)];
        let there = [file("shared", 1, None), file("there", 1, None)];
        let c = Comparison::of(&here, &there);
        let names: Vec<&str> = c.rows().map(|(n, _)| n).collect();
        assert_eq!(names, ["here", "shared", "there"]);
    }

    // ---- the two panes agree -------------------------------------------------

    // The bug this prevents: the second pane computing its own comparison from
    // its own copy of the listings and disagreeing with the first — one pane
    // marking a file "newer" while the other marks it "only here". Flipping is
    // the same answer read from the other seat.
    #[test]
    fn the_other_pane_sees_the_mirror_image_and_not_a_second_opinion() {
        let here = [
            file("newer.txt", 10, Some(2)),
            file("only-here.txt", 1, None),
            file("same.txt", 4, Some(9)),
            dir("shared", 4_096, None),
        ];
        let there = [
            file("newer.txt", 10, Some(1)),
            file("only-there.txt", 1, None),
            file("same.txt", 4, Some(9)),
            dir("shared", 68, None),
        ];

        let flipped = Comparison::of(&here, &there).flipped();
        assert_eq!(flipped, Comparison::of(&there, &here));
        assert_eq!(flipped.verdict("newer.txt"), Some(Verdict::Older));
        assert_eq!(flipped.verdict("only-here.txt"), Some(Verdict::OnlyThere));
        assert_eq!(flipped.verdict("only-there.txt"), Some(Verdict::OnlyHere));
        assert_eq!(flipped.verdict("same.txt"), Some(Verdict::Same));
    }

    #[test]
    fn flipping_twice_is_where_you_started() {
        let here = [file("a", 1, Some(5)), dir("d", 1, None)];
        let there = [file("a", 2, Some(4)), file("e", 1, None)];
        let c = Comparison::of(&here, &there);
        assert_eq!(c.flipped().flipped(), c);
    }

    // ---- what gets marked ----------------------------------------------------

    // "We could not tell" is precisely the row worth pointing at, so it must
    // not be quiet just because it is not a proven difference.
    #[test]
    fn only_a_proven_match_goes_unmarked() {
        assert!(!Verdict::Same.is_notable());
        assert!(!Verdict::BothDirectories.is_notable());
        for v in [
            Verdict::Unknown,
            Verdict::Differs,
            Verdict::Newer,
            Verdict::Older,
            Verdict::OnlyHere,
            Verdict::OnlyThere,
            Verdict::KindClash,
        ] {
            assert!(v.is_notable(), "{v:?} should be marked");
        }
    }

    #[test]
    fn two_empty_listings_compare_to_nothing_rather_than_failing() {
        let c = Comparison::of(&[], &[]);
        assert_eq!(c.rows().count(), 0);
    }
}
