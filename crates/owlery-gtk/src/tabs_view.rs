// SPDX-License-Identifier: GPL-3.0-or-later

//! What the tab strip says and does. No widgets: every decision the strip
//! makes is a function here that `cargo test` runs with no display, and
//! `tabs` renders the answer (invariant #3).
//!
//! **A tab is a whole window** — a local pane and a remote pane, a session, a
//! bookmark sidebar and a queue panel — never one pane of it. That is the
//! shape every dedicated file-transfer client has settled on (FileZilla,
//! WinSCP and Transmit all switch both sides at once), and it is the only shape under which
//! synchronised browsing and directory comparison keep meaning what they say:
//! both are statements about *a pair* of panes, and a tab that swapped only
//! one side would leave "the other pane" pointing at a different pair every
//! time the user changed tab. Per-pane tabs are what general-purpose
//! commanders do, and the one user thread asking a dual-pane file manager for
//! them was answered by its maintainer as an uncommon use-case.
//!
//! Three of the decisions below answer complaints users make about the tabs
//! they already have:
//!
//! * **Tabs to the same host must not read the same.** FileZilla labels every
//!   tab with the site name, so three tabs on one server are three identical
//!   labels and the forum thread is titled "Tabs are difficult to manage".
//!   [`titles`] adds the folder only when the host alone is ambiguous, and a
//!   number only when the folder is too — the shortest label that still tells
//!   two tabs apart, and nothing extra on the tab that is already unique.
//!   The one place the *shortest* label is not the right one is two FTP
//!   addresses that read alike: see [`server_name`], where a number would say
//!   they are the same server when the thing they differ by is encryption.
//! * **Closing the last tab is not closing the window.** WinSCP leaves an
//!   empty workspace; a browser closes. Here it goes back to the connect
//!   sheet, which is what "connect elsewhere" already meant before there were
//!   tabs — so the window has one way of being empty, not two.
//! * **The order is the user's.** [`moved`] is dragging a tab somewhere else
//!   in the strip, which WinSCP has and this did not.
//!   Without it the only way to put a tab in a different place was to
//!   close it and open it again there — on a connected tab, dropping an ssh
//!   session to express a preference about a button.

/// What a tab is about, for naming it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Place {
    /// The host this tab is on or heading for. `None` is the connect sheet.
    pub host: Option<String>,
    /// Where the remote pane is, once it is anywhere.
    pub folder: Option<String>,
    /// Where the local pane is. Not part of the title — a workspace keeps it,
    /// so a restored tab opens both panes where they were.
    pub local: Option<String>,
}

impl Place {
    #[must_use]
    pub fn at(host: &str, folder: &str) -> Place {
        Place {
            host: Some(host.to_owned()),
            folder: Some(folder.to_owned()),
            local: None,
        }
    }

    #[must_use]
    pub fn heading_for(host: &str) -> Place {
        Place {
            host: Some(host.to_owned()),
            folder: None,
            local: None,
        }
    }

    #[must_use]
    pub fn with_local(self, local: &str) -> Place {
        Place {
            local: Some(local.to_owned()),
            ..self
        }
    }
}

/// What the tab strip should call each tab.
///
/// Read together rather than one at a time, because a title is only right
/// relative to its neighbours: "prod" is enough until a second tab opens on
/// prod, at which point both need their folder.
#[must_use]
pub fn titles(places: &[Place]) -> Vec<String> {
    let base: Vec<String> = places
        .iter()
        .enumerate()
        .map(|(i, p)| match (&p.host, &p.folder) {
            (None, _) => "Connect".to_owned(),
            (Some(host), None) => server_name(places, i, host),
            (Some(host), Some(folder)) => {
                let shared = places
                    .iter()
                    .filter(|o| o.host.as_deref() == Some(host.as_str()))
                    .count();
                let shown = server_name(places, i, host);
                if shared > 1 {
                    format!("{shown} · {}", leaf(folder))
                } else {
                    shown
                }
            }
        })
        .collect();
    // Two tabs on the same folder of the same host are the same words, so
    // they are numbered in order of appearance — the first keeps its name,
    // because it was unambiguous until the second arrived.
    let mut seen: Vec<(String, usize)> = Vec::new();
    base.into_iter()
        .map(|title| {
            let n = match seen.iter_mut().find(|(t, _)| *t == title) {
                Some((_, n)) => {
                    *n += 1;
                    *n
                }
                None => {
                    seen.push((title.clone(), 1));
                    1
                }
            };
            if n == 1 {
                title
            } else {
                format!("{title} ({n})")
            }
        })
        .collect()
}

/// What tab `i` calls its server, given who its neighbours are.
///
/// Normally [`crate::connect_view::shown_host`], which is what a person calls
/// that server everywhere else in the window. But `shown_host` drops the parts
/// of an FTP address that are about *reaching* the server rather than naming
/// it — the scheme and the port — so `ftp://owlery@files` and
/// `ftps://owlery@files` both read `owlery@files`, and so do two ports on one
/// machine. Those are different servers: one pair differs by whether anything
/// is encrypted at all.
///
/// The numbering below cannot rescue that, and would make it worse. `(2)` is
/// the word for *the same place, opened twice*, so spending it here would state
/// the one thing that is false — and state it about the difference between a
/// protected session and a plaintext one.
///
/// So when a neighbour's name collides while its host string differs, the title
/// falls back to the host string itself. Deliberately the whole string rather
/// than the scheme alone: it is the address the user typed, it is what every
/// other record of that server is filed under, and it distinguishes every way
/// two addresses can differ instead of the one that prompted this.
fn server_name(places: &[Place], i: usize, host: &str) -> String {
    let shown = crate::connect_view::shown_host(host);
    let ambiguous = places.iter().enumerate().any(|(j, other)| {
        j != i
            && other
                .host
                .as_deref()
                .is_some_and(|o| o != host && crate::connect_view::shown_host(o) == shown)
    });
    if ambiguous {
        host.to_owned()
    } else {
        shown
    }
}

/// The last segment of a path, or `/` for the root.
fn leaf(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/";
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// Whether the strip is on screen at all.
///
/// One tab shows no strip: the window looks exactly as it did before tabs
/// existed, and a row of one tab is chrome that says nothing.
#[must_use]
pub const fn strip_shown(count: usize) -> bool {
    count > 1
}

/// What a tab's content asks of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chrome {
    /// A card the user answers: the connect sheet, the host-key verdict. Fixed
    /// width, and the window is not a workspace while it is the only thing in
    /// it.
    Decision,
    /// The dual-pane browser, which resizes.
    Workspace,
}

/// Whether the window may be resized.
///
/// A lone decision card keeps the fixed frame it has always had. The moment
/// there is a workspace anywhere, or a second tab at all, the window is a
/// workspace whatever the current tab shows — a sheet in a tab beside a
/// browser must not lock the browser to the sheet's size.
#[must_use]
pub fn resizable(chromes: &[Chrome]) -> bool {
    chromes.len() > 1 || chromes.contains(&Chrome::Workspace)
}

/// The window's title: the tab on top, then the app.
///
/// Except while the window is a fixed-size card ([`resizable`] is false): a
/// lone connect sheet, host-key card or password prompt. Then it is plain
/// "Owlery". The title is the one thing a window manager can see change, so it
/// says which of the two shapes the window has: plain "Owlery" is a card and
/// should float at its own size, and "… — Owlery" is a workspace and may be
/// tiled. A Hyprland rule can float on the first and maximize on the
/// second.
///
/// A lone card naming its host ("prod — Owlery" while connecting) used to be
/// allowed, so the second signal could not be trusted, and the rule watched
/// for the window to *grow* instead. A browser reached again from a sheet that
/// was already browser-sized never grew, and stayed floating (2026-11-02).
#[must_use]
pub fn window_title(current: Option<&str>, chromes: &[Chrome]) -> String {
    match current {
        Some(title) if resizable(chromes) => format!("{title} — Owlery"),
        _ => "Owlery".to_owned(),
    }
}

/// What closing a tab does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closing {
    /// Take the tab out, and put the keyboard on this index of what is left.
    Remove { then_active: usize },
    /// It was the only tab: it stays, and shows the connect sheet.
    ReturnToSheet,
}

/// Decide what closing the tab at `closed` does, given `count` tabs of which
/// `active` is the current one.
///
/// Closing the current tab lands on the tab that slides into its place — the
/// one to its right — or the new last tab when it was already last. That is
/// what every browser does, and it is what a user closing three tabs in a
/// row with Ctrl+W expects: the strip empties from where they are, not from
/// somewhere they are not looking.
#[must_use]
pub fn closing(count: usize, closed: usize, active: usize) -> Closing {
    if count <= 1 {
        return Closing::ReturnToSheet;
    }
    let remaining = count - 1;
    let then_active = if active < closed {
        active
    } else if active > closed {
        active - 1
    } else {
        closed.min(remaining - 1)
    };
    Closing::Remove { then_active }
}

/// Where a tab dragged from `from` ends up when it is dropped on the tab at
/// `onto`, or `None` when the drop changes nothing.
///
/// Expressed as *lift, then insert*, which is the only order that gets the two
/// directions right with one rule. Dragging a tab rightwards past its
/// neighbour has to account for the hole the tab left behind — insert-then-lift
/// would put it one slot further along than the pointer was — and dragging
/// leftwards has no hole to account for. Both fall out of removing it first.
///
/// `before` is which half of the target the pointer was on, so the gesture can
/// say "to the left of this one" and "to the right of this one" rather than
/// only "swap with this one". Without it the last position in the strip is
/// unreachable by dropping on the last tab, which is where a user aiming to
/// park a tab at the end will aim.
///
/// The no-op cases are `None` rather than `Some(from)` so the caller cannot
/// redraw and rewrite the workspace for a drag that went nowhere — a tab
/// dropped on itself, or into the gap it already occupies.
#[must_use]
pub const fn moved(from: usize, onto: usize, before: bool) -> Option<usize> {
    let insert = if before { onto } else { onto + 1 };
    let to = if insert > from { insert - 1 } else { insert };
    if to == from {
        None
    } else {
        Some(to)
    }
}

/// Which half of a tab the pointer is on: the left half means "land before
/// this one".
///
/// The midpoint rather than an edge zone. An edge zone needs a third answer
/// for the middle — usually "swap" — and a strip in which the same drop means
/// three things depending on pixels is one where the user cannot predict any
/// of them.
#[must_use]
pub fn lands_before(x: f64, width: f64) -> bool {
    x < width / 2.0
}

/// The tab Ctrl+Tab goes to: the next one along, wrapping.
#[must_use]
pub const fn neighbour(count: usize, active: usize, forward: bool) -> usize {
    if count == 0 {
        return 0;
    }
    if forward {
        (active + 1) % count
    } else {
        (active + count - 1) % count
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_card_is_plain_owlery_and_a_workspace_is_named() {
        use Chrome::{Decision, Workspace};
        // The card is back: nothing connected, no strip.
        assert_eq!(window_title(Some("Connect"), &[Decision]), "Owlery");
        // Still a card while connecting, or showing the host-key card: the
        // window has not become a workspace yet, and the title must not say
        // it has, or a window manager would maximize a fixed-size card.
        assert_eq!(window_title(Some("prod"), &[Decision]), "Owlery");
        // The browser.
        assert_eq!(window_title(Some("prod"), &[Workspace]), "prod — Owlery");
        // A sheet tab beside a session is a workspace, named for its tab.
        assert_eq!(
            window_title(Some("Connect"), &[Workspace, Decision]),
            "Connect — Owlery"
        );
        assert_eq!(window_title(None, &[]), "Owlery");
    }

    use super::*;

    #[test]
    fn a_lone_tab_is_named_by_its_host_alone() {
        assert_eq!(titles(&[Place::at("prod", "/srv/www")]), vec!["prod"]);
    }

    #[test]
    fn tabs_sharing_a_host_add_the_folder_and_only_those_tabs_do() {
        // The FileZilla complaint: three tabs on one server, three identical
        // labels. The unique tab keeps its plain name — decorating it too
        // would make every tab longer to fix a problem it does not have.
        let named = titles(&[
            Place::at("prod", "/srv/www"),
            Place::at("staging", "/srv/www"),
            Place::at("prod", "/var/log"),
        ]);
        assert_eq!(named, vec!["prod · www", "staging", "prod · log"]);
    }

    #[test]
    fn the_same_place_twice_is_numbered_rather_than_repeated() {
        let named = titles(&[
            Place::at("prod", "/srv/www"),
            Place::at("prod", "/srv/www"),
            Place::at("prod", "/srv/www"),
        ]);
        assert_eq!(
            named,
            vec!["prod · www", "prod · www (2)", "prod · www (3)"]
        );
    }

    #[test]
    fn plaintext_and_encrypted_at_one_address_are_never_the_same_tab_numbered() {
        // The two differ by whether anything is encrypted, and `shown_host`
        // drops the one character that says so. Numbering them would announce
        // "the same place, twice" about exactly the pair for which that is the
        // dangerous thing to believe.
        let named = titles(&[
            Place::at("ftp://owlery@files.example.com", "/pub"),
            Place::at("ftps://owlery@files.example.com", "/pub"),
        ]);
        // No folder on either: the addresses already tell them apart, and the
        // rule is the shortest label that does so.
        assert_eq!(
            named,
            vec![
                "ftp://owlery@files.example.com",
                "ftps://owlery@files.example.com"
            ]
        );
        assert!(named.iter().all(|t| !t.contains("(2)")));
    }

    #[test]
    fn two_ports_on_one_machine_are_two_servers_too() {
        // The same rule, and the reason it is stated as "the host strings
        // differ" rather than "the schemes differ": every way two addresses
        // can disagree is a way two tabs can be about different servers.
        let named = titles(&[
            Place::at("ftps://owlery@127.0.0.1:2122", "/"),
            Place::at("ftps://owlery@127.0.0.1:2123", "/"),
        ]);
        assert_eq!(
            named,
            vec![
                "ftps://owlery@127.0.0.1:2122",
                "ftps://owlery@127.0.0.1:2123"
            ]
        );
    }

    #[test]
    fn one_ftp_tab_is_still_called_by_its_short_name() {
        // The address is the fallback for an ambiguity, not the new default:
        // a lone FTP tab reads the way the pane header and the password prompt
        // read, which is what `shown_host` is for.
        assert_eq!(
            titles(&[Place::at("ftps://owlery@files.example.com", "/pub")]),
            vec!["owlery@files.example.com"]
        );
    }

    #[test]
    fn the_same_ftp_address_twice_is_still_numbered() {
        // Same string, so it really is one place opened twice, and the number
        // is the right word for it.
        let named = titles(&[
            Place::at("ftps://owlery@files.example.com", "/pub"),
            Place::at("ftps://owlery@files.example.com", "/pub"),
        ]);
        assert_eq!(
            named,
            vec![
                "owlery@files.example.com · pub",
                "owlery@files.example.com · pub (2)"
            ]
        );
    }

    #[test]
    fn the_root_folder_is_a_slash_not_an_empty_string() {
        let named = titles(&[Place::at("prod", "/"), Place::at("prod", "/srv/")]);
        assert_eq!(named, vec!["prod · /", "prod · srv"]);
    }

    #[test]
    fn a_tab_with_no_host_is_the_connect_sheet() {
        let named = titles(&[Place::default(), Place::at("prod", "/x"), Place::default()]);
        assert_eq!(named, vec!["Connect", "prod", "Connect (2)"]);
    }

    #[test]
    fn a_tab_still_connecting_shows_the_host_it_is_heading_for() {
        // Between the sheet and the browser the tab knows the host and not the
        // folder; a tab titled "Connect" while the host-key card for prod is
        // on it would be a tab that lies about what it is about to do.
        let named = titles(&[Place::heading_for("prod"), Place::at("prod", "/srv")]);
        assert_eq!(named, vec!["prod", "prod · srv"]);
    }

    #[test]
    fn one_tab_shows_no_strip() {
        assert!(!strip_shown(0));
        assert!(!strip_shown(1));
        assert!(strip_shown(2));
    }

    #[test]
    fn a_lone_decision_card_keeps_its_fixed_frame() {
        assert!(!resizable(&[Chrome::Decision]));
        assert!(resizable(&[Chrome::Workspace]));
        // A sheet beside a browser must not shrink the window to the sheet.
        assert!(resizable(&[Chrome::Decision, Chrome::Workspace]));
        assert!(resizable(&[Chrome::Decision, Chrome::Decision]));
    }

    #[test]
    fn closing_the_only_tab_returns_it_to_the_sheet() {
        assert_eq!(closing(1, 0, 0), Closing::ReturnToSheet);
        assert_eq!(closing(0, 0, 0), Closing::ReturnToSheet);
    }

    #[test]
    fn closing_the_current_tab_lands_on_the_one_that_takes_its_place() {
        // Three tabs, the middle one current: the keyboard goes to what was
        // the third, which is now the second.
        assert_eq!(closing(3, 1, 1), Closing::Remove { then_active: 1 });
        // Closing the last one lands on the new last.
        assert_eq!(closing(3, 2, 2), Closing::Remove { then_active: 1 });
        assert_eq!(closing(2, 0, 0), Closing::Remove { then_active: 0 });
    }

    #[test]
    fn closing_another_tab_keeps_the_current_one_current() {
        // Closed from its × with the mouse, while working in a different tab:
        // the keyboard must not move.
        assert_eq!(closing(3, 0, 2), Closing::Remove { then_active: 1 });
        assert_eq!(closing(3, 2, 0), Closing::Remove { then_active: 0 });
    }

    #[test]
    fn ctrl_tab_wraps_in_both_directions() {
        assert_eq!(neighbour(3, 2, true), 0);
        assert_eq!(neighbour(3, 0, false), 2);
        assert_eq!(neighbour(3, 1, true), 2);
        assert_eq!(neighbour(1, 0, true), 0);
        assert_eq!(neighbour(0, 0, true), 0);
    }

    /// Where a strip of `count` tabs ends up, as the order of the original
    /// indices, so a test can say what the user would see rather than assert an
    /// arithmetic result.
    fn strip_after(count: usize, from: usize, onto: usize, before: bool) -> Vec<usize> {
        let mut order: Vec<usize> = (0..count).collect();
        if let Some(to) = moved(from, onto, before) {
            let tab = order.remove(from);
            order.insert(to, tab);
        }
        order
    }

    #[test]
    fn dragging_a_tab_left_puts_it_where_the_pointer_was() {
        // Four tabs, the last dragged onto the left half of the first: it
        // becomes the first and everything else shifts right.
        assert_eq!(moved(3, 0, true), Some(0));
        assert_eq!(strip_after(4, 3, 0, true), vec![3, 0, 1, 2]);
        // Onto the right half of the first: after it.
        assert_eq!(strip_after(4, 3, 0, false), vec![0, 3, 1, 2]);
    }

    #[test]
    fn dragging_a_tab_right_accounts_for_the_hole_it_left() {
        // The first dragged onto the right half of the third. Naively that is
        // index 3, but the tab is no longer in front of them — it lands second
        // from the end, which is where the pointer was.
        assert_eq!(moved(0, 2, false), Some(2));
        assert_eq!(strip_after(4, 0, 2, false), vec![1, 2, 0, 3]);
        // And onto the left half of the third: in front of it.
        assert_eq!(strip_after(4, 0, 2, true), vec![1, 0, 2, 3]);
    }

    #[test]
    fn the_end_of_the_strip_is_reachable() {
        // The right half of the last tab. Without a side to the gesture this
        // position could not be expressed at all, and parking a tab at the end
        // is the move the strip is most often rearranged for.
        assert_eq!(strip_after(3, 0, 2, false), vec![1, 2, 0]);
        assert_eq!(strip_after(3, 1, 2, false), vec![0, 2, 1]);
    }

    #[test]
    fn a_drag_that_went_nowhere_is_not_a_reorder() {
        // Dropped on itself, either half, and dropped into the gap it already
        // occupies — the right half of its left neighbour, the left half of its
        // right neighbour. All four leave the strip alone, and saying so here
        // is what stops the caller redrawing and rewriting the workspace for a
        // gesture the user would describe as "nothing happened".
        assert_eq!(moved(2, 2, true), None);
        assert_eq!(moved(2, 2, false), None);
        assert_eq!(moved(2, 1, false), None);
        assert_eq!(moved(2, 3, true), None);
    }

    #[test]
    fn reordering_never_loses_or_repeats_a_tab() {
        // Every drop in a strip of five, both halves of every target: the
        // result is always a permutation. A reorder that dropped a tab would
        // leave a live ssh session with no button to close it.
        for from in 0..5 {
            for onto in 0..5 {
                for before in [true, false] {
                    let order = strip_after(5, from, onto, before);
                    let mut sorted = order.clone();
                    sorted.sort_unstable();
                    assert_eq!(
                        sorted,
                        vec![0, 1, 2, 3, 4],
                        "{from}->{onto} before={before}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_pointer_picks_a_side_at_the_midpoint() {
        assert!(lands_before(10.0, 100.0));
        assert!(lands_before(49.9, 100.0));
        assert!(!lands_before(50.0, 100.0));
        assert!(!lands_before(90.0, 100.0));
        // A button with no width yet cannot be aimed at; landing after it is
        // the answer that needs no special case at the caller.
        assert!(!lands_before(0.0, 0.0));
    }
}
