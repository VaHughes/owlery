// SPDX-License-Identifier: GPL-3.0-or-later

//! Moving both panes together.
//!
//! FileZilla #1699, open since 2006, and the reason it is worth getting right
//! rather than quickly: the feature is only useful if you can *trust* it. A
//! synchronised pane that quietly stops following, or that follows to somewhere
//! you did not mean, is worse than no synchronisation at all — you act on what
//! you think is on screen.
//!
//! The rule is **relative movement, never mirrored absolute paths.** Going from
//! `/var/www/site` into `blog` moves the other pane from wherever *it* is into
//! its own `blog`. The two sides are usually rooted differently — `/home/u/site`
//! and `/var/www/site` — so copying the absolute path across would send the
//! other pane somewhere that has nothing to do with the work, and on the remote
//! side that is a path the user has to check before typing `rm`.
//!
//! Three things this deliberately will not do:
//!
//! 1. **Follow a jump.** Typing an absolute path, or clicking a breadcrumb
//!    segment above the shared root, is not a relative movement — there is no
//!    honest answer to "where does that put the other pane". It stays, and says
//!    why. Guessing is how a pane ends up somewhere the user did not look at.
//! 2. **Create anything.** If the other side has no `blog`, the panes have
//!    genuinely diverged; the answer is to say so, not to make a directory the
//!    user never asked for.
//! 3. **Decide whether the destination exists.** That is a listing, which is
//!    I/O, which is the caller's job — this module says *where* to try. Keeping
//!    it pure is what lets every rule above be a unit test rather than something
//!    you find out about on a live server.
//!
//! The caller must also make a followed move non-originating, or pane A moves
//! pane B, whose move moves pane A, for ever. That is a wiring rule this module
//! cannot enforce; [`Follow`] exists partly so the call site has an obvious
//! place to hang it.

/// Where the other pane should go when this one moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Follow {
    /// Go here. The caller still has to succeed at listing it.
    To(String),
    /// Do not move, for this reason.
    Stay(Stay),
}

/// Why the other pane is not following.
///
/// Typed rather than a bare "no", because the pane header has to *say* it. A
/// synchronised pane that silently stopped tracking is the failure mode that
/// makes this feature untrustworthy, and "it did not move" with no explanation
/// is indistinguishable from a bug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stay {
    /// The move was not a step in or out — an absolute jump, or a breadcrumb
    /// click above the point where the two panes were in step.
    NotARelativeMove,
    /// Moving up would go above the other pane's root, so there is nowhere to
    /// follow to.
    AlreadyAtRoot,
}

impl Stay {
    /// What the pane header says. Short, because it sits in a header, and
    /// specific, because "not synced" tells the user nothing they can act on.
    #[must_use]
    pub fn message(&self) -> &'static str {
        match self {
            Stay::NotARelativeMove => "not following: that was a jump, not a step",
            Stay::AlreadyAtRoot => "not following: already at the top",
        }
    }
}

/// Split a POSIX path into its segments, ignoring empty ones.
///
/// Repeated and trailing slashes are the normal state of a path that has been
/// assembled by string concatenation, which is what a breadcrumb click and a
/// typed path both produce.
fn segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// Join segments back into an absolute POSIX path.
fn join(parts: &[&str]) -> String {
    if parts.is_empty() {
        return "/".to_owned();
    }
    format!("/{}", parts.join("/"))
}

/// Where the other pane goes, given the move this pane just made.
///
/// `from` and `to` are the moving pane's old and new directories; `other` is
/// where the other pane currently is. All three are absolute POSIX paths.
#[must_use]
pub fn follow(from: &str, to: &str, other: &str) -> Follow {
    let (from, to, other) = (segments(from), segments(to), segments(other));

    // A step *into* something: `to` is `from` plus one or more segments. More
    // than one is a legitimate single move — a breadcrumb can jump several
    // levels down, and a typed relative path can be `a/b/c`.
    if to.len() > from.len() && to.starts_with(from.as_slice()) {
        let mut result = other;
        result.extend_from_slice(&to[from.len()..]);
        return Follow::To(join(&result));
    }

    // A step *out*: `from` is `to` plus some segments, so both panes go up by
    // the same number of levels.
    if from.len() > to.len() && from.starts_with(to.as_slice()) {
        let up = from.len() - to.len();
        if up > other.len() {
            // The other pane is shallower than this one and would be pushed
            // above its own root. Refusing is the honest answer: `/` is a real
            // place, and silently landing there is not what "follow me up two"
            // meant.
            return Follow::Stay(Stay::AlreadyAtRoot);
        }
        return Follow::To(join(&other[..other.len() - up]));
    }

    // Same place — a re-list rather than a move. Nothing to do, and saying
    // "stay" here is not a failure, so it reports the same as a jump would only
    // if it really is one. An identical path is neither.
    if from == to {
        return Follow::To(join(&other));
    }

    // Anything else — a sideways move, or an unrelated absolute path — has no
    // relative reading.
    Follow::Stay(Stay::NotARelativeMove)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stepping_into_a_folder_takes_the_other_pane_into_its_own() {
        // The point of the whole feature: the two sides are rooted differently
        // and stay in step by *movement*, not by path.
        assert_eq!(
            follow("/var/www/site", "/var/www/site/blog", "/home/u/site"),
            Follow::To("/home/u/site/blog".to_owned())
        );
    }

    #[test]
    fn stepping_out_takes_the_other_pane_up_the_same_number_of_levels() {
        assert_eq!(
            follow("/var/www/site/blog", "/var/www/site", "/home/u/site/blog"),
            Follow::To("/home/u/site".to_owned())
        );
        // Several levels at once, which a breadcrumb click produces.
        assert_eq!(
            follow("/a/b/c/d", "/a", "/x/y/z/w"),
            Follow::To("/x".to_owned())
        );
    }

    #[test]
    fn a_jump_to_an_unrelated_path_is_refused_rather_than_guessed_at() {
        // There is no honest answer to "where does /etc put the other pane".
        // Mirroring the absolute path would send it somewhere the user never
        // looked at — and on the remote side that is the path they check before
        // typing rm.
        assert_eq!(
            follow("/var/www/site", "/etc", "/home/u/site"),
            Follow::Stay(Stay::NotARelativeMove)
        );
        // Sideways within the same parent is also a jump: `site` and `other`
        // are siblings, and there is no reason to think the far side has one.
        assert_eq!(
            follow("/var/www/site", "/var/www/other", "/home/u/site"),
            Follow::Stay(Stay::NotARelativeMove)
        );
    }

    #[test]
    fn going_up_further_than_the_other_pane_can_is_refused_not_clamped() {
        // Clamping to `/` would put a pane at the filesystem root without
        // anybody asking for it, which is the one place a stray Delete is
        // worst. Refusing keeps the user where they were and says why.
        assert_eq!(
            follow("/a/b/c", "/", "/home/u"),
            Follow::Stay(Stay::AlreadyAtRoot)
        );
        // Exactly to the root is allowed — it is a real destination, and the
        // movement is still one the other pane can make.
        assert_eq!(follow("/a/b", "/", "/x/y"), Follow::To("/".to_owned()));
    }

    #[test]
    fn a_relist_of_the_same_directory_leaves_the_other_pane_where_it_is() {
        // A refresh is not a move. Reporting it as a failed follow would put a
        // "not following" message on screen every time the pane redrew.
        assert_eq!(
            follow("/var/www", "/var/www", "/home/u"),
            Follow::To("/home/u".to_owned())
        );
    }

    #[test]
    fn paths_that_were_assembled_by_concatenation_still_work() {
        // Trailing and doubled slashes are the normal state of a path built by
        // joining strings, which is what a breadcrumb click and a typed path
        // both produce.
        assert_eq!(
            follow("/var/www/", "/var/www//blog/", "/home/u/site/"),
            Follow::To("/home/u/site/blog".to_owned())
        );
    }

    #[test]
    fn the_refusal_says_something_the_user_can_act_on() {
        // A synchronised pane that stops tracking without saying so is the
        // failure that makes the feature untrustworthy: "it did not move" is
        // indistinguishable from a bug.
        assert!(Stay::NotARelativeMove.message().contains("jump"));
        assert!(Stay::AlreadyAtRoot.message().contains("top"));
    }

    #[test]
    fn a_pane_at_the_root_can_still_be_followed_downwards() {
        assert_eq!(follow("/", "/srv", "/"), Follow::To("/srv".to_owned()));
    }
}
