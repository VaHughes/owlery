// SPDX-License-Identifier: GPL-3.0-or-later

//! The connect sheet, as data.
//!
//! Fourth module on this crate's seam: what the sheet lists, what it says about
//! each host, and — the part worth being careful about — *what pressing Connect
//! actually connects to*. All of it runs under `cargo test` with no display.
//!
//! The sheet has two ways in and they must not fight: a typed address and a list
//! of saved sites and hosts read from `ssh_config`. [`target_for`] is what
//! resolves the conflict, so there is no chance of the button and the list
//! disagreeing about where the user is going.

use crate::bookmarks::{Bookmark, Row};
use owlery_transport::hosts::Resolved;

/// One of the two shapes the window can be, as the sheet offers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneOption {
    /// What the radio says.
    pub label: &'static str,
    /// The line under it. Both describe what the user would *see*, not what
    /// the setting is called — somebody who has never used a transfer client
    /// cannot pick between "dual-pane" and "Explorer mode", which is the WinSCP
    /// wording this replaces.
    pub detail: &'static str,
    /// What picking it sets `single_pane` to.
    pub single: bool,
}

/// The question the first sheet asks about the shape of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneQuestion {
    pub heading: &'static str,
    /// Both options, in the order they are drawn. The first is preselected.
    pub options: [PaneOption; 2],
    /// That this is not a decision anyone is stuck with.
    pub note: &'static str,
}

/// Whether the sheet asks which shape the window should be, and in what words.
///
/// Which way should the default point? This is the third
/// answer: **stop having a default to be wrong about.** WinSCP — the precedent
/// for offering both — asks once, on
/// first run, and never again. Asking is cheaper than guessing and it is more
/// honest than either guess, because the two camps in that question are real
/// and neither of them is a majority of anything we have measured.
///
/// Asked **once, ever**, not once per launch. `chosen` is the settings flag,
/// and connecting sets it whether or not the user touched the radios — see
/// [`settled_by_connecting`], which is the half of this that stops the
/// question being a nag.
#[must_use]
pub const fn pane_question(chosen: bool) -> Option<PaneQuestion> {
    if chosen {
        return None;
    }
    Some(PaneQuestion {
        heading: "HOW DO YOU WANT THE WINDOW?",
        options: [
            PaneOption {
                label: "Two panes",
                detail: "Your files on the left, the server on the right. F5 copies between them.",
                single: false,
            },
            PaneOption {
                label: "Just the server",
                detail: "One list, like a file manager. Sending files still works.",
                single: true,
            },
        ],
        note: "You can change this later in Settings.",
    })
}

/// Whether connecting without touching the radios counts as an answer.
///
/// It does, and that is the whole of why this question is asked rather than
/// nagged. The two-pane option is preselected, so a person who reads the
/// question and connects has chosen it as surely as one who clicked it —
/// and a person who ignored the question entirely has told us they do not
/// care, which is a preference the window must not keep re-asking about.
///
/// The alternative — leaving the flag unset until a radio is clicked — brings
/// the question back on the next launch, and the launch after that, for
/// exactly the users who have already demonstrated they have no opinion.
#[must_use]
pub const fn settled_by_connecting(chosen: bool) -> bool {
    !chosen
}

/// One row of the host list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRow {
    /// The SSH alias or canonical address. Never connect to a display name.
    pub alias: String,
    /// What ssh says it resolves to. Empty until ssh has been asked — the sheet
    /// lists names immediately and fills these in as the answers arrive, because
    /// resolving fifty hosts before showing anything is a sheet that feels
    /// broken on a large config.
    pub detail: String,
    /// The one fact about this host worth a badge, if there is one.
    pub badge: Option<String>,
    /// Both folders belong to this row, even if another row has the same name.
    pub bookmark: Option<Bookmark>,
}

impl HostRow {
    /// A row for an alias nothing has resolved yet.
    #[must_use]
    pub fn pending(alias: &str) -> HostRow {
        HostRow {
            alias: alias.to_owned(),
            detail: String::new(),
            badge: None,
            bookmark: None,
        }
    }

    /// Fill in what `ssh -G` said.
    ///
    /// A hostname identical to the alias is dropped rather than shown twice.
    /// ssh defaults `HostName` to the name you typed, so an alias with no
    /// `HostName` of its own resolves to itself — and a row reading
    /// "nas    nas" is a column of noise that makes the rows with real detail
    /// harder to pick out.
    #[must_use]
    pub fn resolved(alias: &str, r: &Resolved) -> HostRow {
        HostRow {
            alias: alias.to_owned(),
            detail: if r.host_name == alias {
                String::new()
            } else {
                r.host_name.clone()
            },
            badge: badge_for(r),
            bookmark: None,
        }
    }

    /// A hand-edited file may contain a malformed address or an inline
    /// password. Apply the address field's rules before rendering anything.
    pub fn saved(row: &Row) -> Option<Self> {
        let place = row.place();
        let alias = row.address()?;
        let detail = match place.remote.as_str() {
            "" | "." => alias.clone(),
            path => format!("{alias} · {path}"),
        };
        Some(Self {
            alias,
            detail,
            badge: Some(row.label().map_or("Bookmark", |label| label.title()).into()),
            bookmark: Some(place.clone()),
        })
    }

    #[must_use]
    pub fn name(&self) -> &str {
        self.bookmark
            .as_ref()
            .map_or(&self.alias, |place| &place.name)
    }

    /// DNS details can arrive after selection. Match the actual destination.
    #[must_use]
    pub fn same_site(&self, other: &Self) -> bool {
        self.alias == other.alias && self.bookmark == other.bookmark
    }
}

/// The single most useful thing to say about a host in a few characters.
///
/// One badge, not three: the row is a glance, and a line of chips is something
/// to read. The order is by how much it changes what the connection *is* — a
/// jump host means the traffic goes somewhere else entirely, a non-default port
/// means this is not the machine you would reach by typing the hostname, and a
/// different username is a smaller surprise than either. A host with none of
/// these is ordinary and gets nothing, which is what makes the badges worth
/// noticing.
/// How a stored host string reads on screen.
///
/// An SSH host is shown as the user typed it, because that is what `ssh` was
/// given and what they will type again. An FTP address is stored as a URL so
/// that one string can name either kind of server, but nobody wants to read
/// `ftps://owlery@127.0.0.1:2122` in a tab, a pane header or a password prompt:
/// the scheme is the gate card's business and the port is the address's.
/// `user@host` is what `ssh` users already read.
#[must_use]
pub fn shown_host(host: &str) -> String {
    match owlery_transport::FtpAddress::parse(host) {
        Ok(Some(ftp)) => format!("{}@{}", ftp.user, ftp.host),
        _ => host.to_owned(),
    }
}

#[must_use]
pub fn badge_for(r: &Resolved) -> Option<String> {
    if let Some(jump) = &r.proxy_jump {
        return Some(format!("via {jump}"));
    }
    if r.port != 22 && r.port != 0 {
        return Some(format!("port {}", r.port));
    }
    None
}

/// Where Connect goes, given what is typed and what is selected.
///
/// **Typed text wins.** If the user has typed something, that is the most recent
/// statement of intent, and connecting to a highlighted row instead would be the
/// app overriding them — the kind of thing that gets a client uninstalled after
/// it deploys to the wrong server. `None` means Connect is not offered at all,
/// rather than offered and inert.
///
/// The typed value is passed to `ssh` verbatim, so `user@host`, a bare alias and
/// a hostname all work for the same reason they work in a terminal: we are not
/// the one interpreting them.
pub fn target_for(
    typed: &str,
    selected: Option<&str>,
) -> Result<Option<String>, owlery_transport::AddressError> {
    let host = if typed.trim().is_empty() {
        selected.unwrap_or_default().trim()
    } else {
        typed.trim()
    };
    if host.is_empty() {
        return Ok(None);
    }
    owlery_transport::Target {
        host: host.to_owned(),
        config_file: None,
    }
    .canonical_host()
    .map(Some)
}

/// Whether a row survives the filter box.
///
/// Matches the alias *and* what it resolves to, because people remember hosts
/// both ways — "the one called prod" and "the one at 10.4.0.11" — and a filter
/// that only searched the name would hide the row the user is describing to
/// themselves. Case-insensitive; substring rather than prefix, since a filter
/// that only matched from the start would miss `web-prod` when typing "prod".
#[must_use]
pub fn matches(row: &HostRow, filter: &str) -> bool {
    let needle = filter.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    row.name().to_lowercase().contains(&needle) || row.detail.to_lowercase().contains(&needle)
}

/// The line under the list: where these came from and how many there are.
#[must_use]
pub fn provenance(config: Option<&std::path::Path>, total: usize, shown: usize) -> String {
    let Some(config) = config else {
        return "No ssh config found — type an address above.".to_owned();
    };
    let where_from = config.display();
    if total == 0 {
        return format!("No hosts in {where_from} yet — type an address above.");
    }
    let hosts = if total == 1 { "host" } else { "hosts" };
    if shown == total {
        format!("{total} {hosts} · read live from {where_from}")
    } else {
        // Say what is hidden, not just what is left: a filtered list that looks
        // like the whole list is how a user concludes a host has disappeared.
        format!("{shown} of {total} {hosts} · read live from {where_from}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_launch_asks_which_shape_the_window_should_be() {
        let q = pane_question(false).expect("asked on a fresh install");
        // Two panes is preselected: it is what the research points at
        // and what the window has always done,
        // so ignoring the question changes nothing for anybody.
        assert!(!q.options[0].single, "two panes is first and preselected");
        assert!(q.options[1].single);
        // Neither option is named after the setting. "Dual-pane" and
        // "Explorer mode" are words for people who already know the answer.
        for option in q.options {
            let label = option.label.to_lowercase();
            assert!(!label.contains("pane") || label == "two panes", "{label}");
            assert!(!label.contains("explorer"), "{label}");
            assert!(!option.detail.is_empty());
            // A run of spaces inside a wrapped label draws as a gap across the
            // sheet. Nothing about the string being non-empty catches it, and
            // it took a screenshot to see the first time.
            assert!(!option.detail.contains("  "), "{}", option.detail);
            assert!(!option.label.contains("  "), "{}", option.label);
        }
        assert!(q.note.contains("Settings"), "the way back is named");
    }

    #[test]
    fn it_is_asked_once_ever_and_not_once_per_launch() {
        assert_eq!(pane_question(true), None);
        // And the flag that silences it is set by connecting, not only by
        // clicking a radio — otherwise the people who have no opinion are
        // exactly the people asked again tomorrow.
        assert!(settled_by_connecting(false));
        assert!(!settled_by_connecting(true));
    }
    use std::path::Path;

    fn resolved(host: &str, port: u16, jump: Option<&str>) -> Resolved {
        Resolved {
            host_name: host.to_owned(),
            user: "deploy".to_owned(),
            port,
            proxy_jump: jump.map(str::to_owned),
            identity_files: Vec::new(),
        }
    }

    // ---- where Connect actually goes ---------------------------------------

    #[test]
    fn bookmarks_show_their_names_and_keep_their_address_and_folders() {
        use crate::bookmarks::{Bookmarks, Label};
        let mut list = Bookmarks::default();
        for folder in ["/proofs", "/prints"] {
            list.save_place(Bookmark {
                name: "Photo studio".into(),
                host: "ftps://alex@studio.example:2122".into(),
                remote: folder.into(),
                local: "/photos".into(),
            });
        }
        list.set_label(0, Some(Label::Production));
        let first = HostRow::saved(&list.items()[0]).unwrap();
        let second = HostRow::saved(&list.items()[1]).unwrap();
        assert_eq!(first.name(), "Photo studio");
        assert_eq!(first.alias, "ftps://alex@studio.example:2122");
        assert_eq!(first.badge.as_deref(), Some("Production"));
        assert!(matches(&first, "photo"));
        assert!(matches(&first, "studio.example"));
        assert!(matches(&first, "/proofs"));
        assert!(!first.same_site(&second));
        assert!(!first.same_site(&HostRow::pending("Photo studio")));
        assert_eq!(first.bookmark.as_ref().unwrap().local, "/photos");
        assert_eq!(second.bookmark.as_ref().unwrap().remote, "/prints");
    }

    #[test]
    fn an_invalid_bookmark_cannot_put_a_password_on_the_connect_screen() {
        let mut list = crate::bookmarks::Bookmarks::default();
        list.save_place(Bookmark {
            name: "Photos".into(),
            host: "ftps://alex:private@studio.example".into(),
            local: "/photos".into(),
            remote: ".".into(),
        });
        assert!(HostRow::saved(&list.items()[0]).is_none());
    }

    #[test]
    fn typing_an_address_beats_whatever_is_highlighted() {
        // The scenario this protects: a row is selected, the user types a
        // different host, presses Connect — and must not reach the selection.
        assert_eq!(
            target_for("staging.example.com", Some("prod"))
                .unwrap()
                .as_deref(),
            Some("staging.example.com")
        );
    }

    #[test]
    fn a_selection_is_used_only_when_nothing_is_typed() {
        assert_eq!(
            target_for("", Some("prod")).unwrap().as_deref(),
            Some("prod")
        );
        // Whitespace is not typing. Otherwise a stray space silently disables
        // the list and connects to " ".
        assert_eq!(
            target_for("   ", Some("prod")).unwrap().as_deref(),
            Some("prod")
        );
    }

    #[test]
    fn with_nothing_typed_and_nothing_picked_there_is_nowhere_to_go() {
        assert_eq!(target_for("", None).unwrap(), None);
        assert_eq!(target_for("  ", Some("  ")).unwrap(), None);
    }

    #[test]
    fn a_typed_address_is_passed_through_untouched() {
        // ssh understands user@host, bare aliases and hostnames. Interpreting
        // any of them here would be us re-deciding what ssh already decides.
        for typed in [
            "deploy@prod.example.com",
            "prod",
            "10.4.0.11",
            "user@10.0.0.1",
        ] {
            assert_eq!(target_for(typed, None).unwrap().as_deref(), Some(typed));
        }
        // Trimmed, though: a trailing space from a paste is not part of a host.
        assert_eq!(
            target_for("  prod  ", None).unwrap().as_deref(),
            Some("prod")
        );
    }

    #[test]
    fn an_ftp_address_is_shown_as_user_at_host_and_an_ssh_one_as_typed() {
        assert_eq!(
            shown_host("ftps://owlery@127.0.0.1:2122"),
            "owlery@127.0.0.1"
        );
        assert_eq!(
            shown_host("ftp://anonymous@files.example.com"),
            "anonymous@files.example.com"
        );
        assert_eq!(
            shown_host("deploy@prod.example.com"),
            "deploy@prod.example.com"
        );
        assert_eq!(shown_host("prod"), "prod");
    }

    #[test]
    fn an_ftp_address_is_spelled_canonically_and_a_foreign_scheme_is_refused() {
        // The only interpreting this function does, and only so that one
        // server has one spelling everywhere it is stored.
        assert_eq!(
            target_for("ftps://owlery@127.0.0.1:2122/", None)
                .unwrap()
                .as_deref(),
            Some("ftps://owlery@127.0.0.1:2122")
        );
        assert_eq!(
            target_for("FTP://files.example.com:21", None)
                .unwrap()
                .as_deref(),
            Some("ftp://anonymous@files.example.com")
        );
        let refused = target_for("sftp://user@host", None).unwrap_err();
        assert!(
            refused.to_string().contains("ssh_config alias"),
            "{refused}"
        );
    }

    // ---- badges --------------------------------------------------------------

    #[test]
    fn the_badge_names_the_biggest_surprise_about_a_host() {
        // A jump host outranks a port: it changes where the traffic goes, not
        // just which door it knocks on.
        assert_eq!(
            badge_for(&resolved("prod.example", 2222, Some("bastion"))).as_deref(),
            Some("via bastion")
        );
        assert_eq!(
            badge_for(&resolved("prod.example", 2222, None)).as_deref(),
            Some("port 2222")
        );
    }

    #[test]
    fn an_ordinary_host_gets_no_badge() {
        // Which is what makes a badge worth looking at. Port 22 is the default,
        // and 0 means ssh told us nothing.
        assert_eq!(badge_for(&resolved("prod.example", 22, None)), None);
        assert_eq!(badge_for(&resolved("prod.example", 0, None)), None);
    }

    #[test]
    fn a_hostname_identical_to_the_alias_is_not_repeated() {
        // ssh defaults HostName to the name you typed, so this is the common
        // case for a bare `Host nas` — and "nas   nas" is a column of noise.
        let row = HostRow::resolved("nas", &resolved("nas", 22, None));
        assert!(row.detail.is_empty());
        // The badge still appears, because that is not a repeat of anything.
        let row = HostRow::resolved("nas", &resolved("nas", 2222, None));
        assert!(row.detail.is_empty());
        assert_eq!(row.badge.as_deref(), Some("port 2222"));
    }

    #[test]
    fn a_row_starts_unresolved_and_stays_usable() {
        // The sheet lists names as soon as it has them; resolving fifty hosts
        // before showing anything is a sheet that feels broken.
        let row = HostRow::pending("prod");
        assert_eq!(row.alias, "prod");
        assert!(row.detail.is_empty());
        assert_eq!(row.badge, None);
        assert_eq!(
            target_for("", Some(&row.alias)).unwrap().as_deref(),
            Some("prod")
        );
    }

    // ---- filtering -----------------------------------------------------------

    #[test]
    fn the_filter_searches_the_name_and_what_it_resolves_to() {
        let row = HostRow::resolved("db-01", &resolved("10.4.0.11", 22, None));
        assert!(matches(&row, "db"));
        assert!(
            matches(&row, "10.4"),
            "people remember hosts by address too"
        );
        assert!(!matches(&row, "web"));
    }

    #[test]
    fn the_filter_ignores_case_and_matches_anywhere_in_the_name() {
        let row = HostRow::resolved("web-prod", &resolved("Prod.Example", 22, None));
        assert!(matches(&row, "PROD"));
        assert!(
            matches(&row, "prod"),
            "not just a prefix — web-prod contains it"
        );
        assert!(matches(&row, "EXAMPLE"));
    }

    #[test]
    fn an_empty_filter_hides_nothing() {
        let row = HostRow::pending("prod");
        assert!(matches(&row, ""));
        assert!(matches(&row, "   "));
    }

    // ---- the provenance line -------------------------------------------------

    #[test]
    fn the_line_says_where_the_list_came_from() {
        let cfg = Path::new("/home/u/.ssh/config");
        assert_eq!(
            provenance(Some(cfg), 12, 12),
            "12 hosts · read live from /home/u/.ssh/config"
        );
        assert!(provenance(Some(cfg), 1, 1).starts_with("1 host ·"));
    }

    #[test]
    fn a_filtered_list_says_what_it_is_hiding() {
        // A filtered list that looks like the whole list is how a user concludes
        // a host has vanished from their config.
        let line = provenance(Some(Path::new("/home/u/.ssh/config")), 12, 3);
        assert!(line.starts_with("3 of 12 hosts"), "{line}");
    }

    #[test]
    fn no_config_and_an_empty_config_both_point_at_the_address_field() {
        // Neither is an error, and both need the same next step from the user.
        assert!(provenance(None, 0, 0).contains("type an address"));
        assert!(provenance(Some(Path::new("/x/config")), 0, 0).contains("type an address"));
    }
}
