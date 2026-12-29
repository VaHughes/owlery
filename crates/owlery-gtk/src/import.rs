// SPDX-License-Identifier: GPL-3.0-or-later

//! Bringing saved connections across from FileZilla and PuTTY.
//!
//! Nobody switches clients if it means typing forty sites in again.
//!
//! **What an import produces is `Host` blocks in the user's ssh_config**, not
//! rows in a database of our own. Owlery has no site store — invariant 12, we
//! enumerate names and `ssh` resolves them — so there is nowhere else for an
//! imported site to go, and that turns out to be the better end of the deal:
//! after importing, `ssh mysite` and `scp file mysite:` work in the terminal
//! too. FileZilla cannot give anyone that, because its sites only exist inside
//! FileZilla.
//!
//! Three rules follow from the rest of the project and are not negotiable here:
//!
//! 1. **A saved password is never imported.** FileZilla stores them in plain
//!    text or base64 in `sitemanager.xml`, which is the specific thing
//!    people distrust it for. Owlery writes
//!    nothing unless the user ticks a box, so an importer that quietly moved
//!    forty passwords into a config file would break that promise on the way in.
//!    Passwords are *counted and reported*, never copied.
//! 2. **Append, never rewrite** — the same rule as `known_hosts`, for the same
//!    reason: it is the user's file and other tools read it. A `Host` block
//!    appended to the end of a config is always valid, because a `Host` line
//!    ends whatever block preceded it. (An `Include` would *not* be safe to
//!    append, which is why this does not use one — see `hosts::aliases`.)
//! 3. **A name already in the config is left alone**, never overwritten. Re-run
//!    an import after editing a host by hand and the hand edit survives; the
//!    report says which ones were skipped for that reason rather than silently
//!    doing nothing.
//!
//! Everything here is pure: parsing, planning and rendering take strings and
//! return values, so the decisions are unit-tested with no files and no display.

use std::collections::HashSet;
use std::fmt;

/// Which client a set of sites came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    FileZilla,
    PuTTY,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Source::FileZilla => "FileZilla",
            Source::PuTTY => "PuTTY",
        })
    }
}

/// One saved connection, as the other client recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    /// What the user called it. For FileZilla this includes the folder path, so
    /// two sites called "prod" in different folders stay distinguishable.
    pub name: String,
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    /// A key file the other client pointed at. PuTTY's are `.ppk`, which `ssh`
    /// cannot read — see [`Note::PpkKey`].
    pub key_file: Option<String>,
    /// Which protocol the other client had this site down as, and therefore
    /// where in Owlery it can land at all.
    pub kind: Kind,
    /// Whether the source file held a password for this site. The password
    /// itself is deliberately not carried — there is no field for it here, so
    /// there is no way for one to reach a config file by accident.
    pub had_password: bool,
}

/// What kind of server a saved site names, and so where it can go.
///
/// Owlery has no site store of its own (invariant 12), so an import has exactly
/// two places to put something: the user's `ssh_config`, and the bookmark
/// sidebar. Which one a site goes to is decided *here*, from the source file,
/// rather than at the point of writing — the plan has to be able to say what it
/// is going to do before it does any of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// SFTP over ssh. Becomes a `Host` block in the user's `ssh_config`, which
    /// is also what makes `ssh <name>` work in their terminal afterwards.
    Sftp,
    /// FTP or FTPS. Becomes a **bookmark** holding an `ftp://` or `ftps://`
    /// address.
    ///
    /// Until FTP was an address rather than a checkbox (2026-09-05) these were
    /// skipped, and the reason given was true: an FTP server has nowhere in
    /// `ssh_config` to live. It still has nowhere — but it no longer needs
    /// anywhere, because a host string with a scheme *is* the server
    /// (`owlery-transport::address`), and the bookmark sidebar stores host
    /// strings. So the site that used to be dropped now arrives as a row the
    /// user can click.
    Ftp {
        /// `ftps://` — explicit `AUTH TLS` before the login. See
        /// [`Note::OpportunisticTls`] for the one case where this is *our*
        /// decision rather than the source file's.
        encrypted: bool,
        /// FileZilla's plain `FTP`, which means "try `AUTH TLS`, fall back to
        /// the clear if the server will not". Owlery has no such mode on
        /// purpose, so the import has to choose one, and it chooses the
        /// encrypted one — see [`Note::OpportunisticTls`].
        opportunistic: bool,
    },
    /// Something Owlery does not speak, named rather than numbered: "skipped:
    /// it is 12" tells a user nothing they can act on.
    Other(String),
    /// FTPS with TLS from the first byte, conventionally on port 990.
    ///
    /// Its own variant rather than an [`Kind::Other`] string because the advice
    /// is specific and worth giving: `owlery-transport`'s FTP arm implements
    /// only the explicit form (RFC 4217 deprecates this one, and suppaftp puts
    /// it behind a feature called `deprecated`), and most servers offering
    /// implicit TLS on 990 also offer explicit TLS on 21.
    ImplicitFtps,
}

/// Something true of an imported site that the user should be told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// The source file held a password. It was not copied.
    PasswordNotImported,
    /// PuTTY's own key format, which `ssh` cannot read.
    PpkKey(String),
    /// The source had this site as FileZilla's plain `FTP`, which negotiates
    /// TLS if the server offers it and silently sends everything in the clear
    /// if it does not. Owlery imports it as `ftps://`, which requires TLS.
    OpportunisticTls,
}

impl fmt::Display for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Note::PasswordNotImported => f.write_str(
                "a saved password was found and not imported — Owlery will ask, and store it \
                 only if you tick the box",
            ),
            Note::PpkKey(path) => write!(
                f,
                "the key is PuTTY's own format, which ssh cannot read: {path} — \
                 convert it with `puttygen {path} -O private-openssh -o <newkey>`"
            ),
            // Said out loud because it is the one place an import *changes* what
            // the site meant. FileZilla's plain FTP falls back to the clear
            // when a server will not do TLS, so the user may never have been
            // told which of the two they have been using. Owlery has no such
            // mode: it is imported as the encrypted one, so a server with no
            // TLS now fails instead of quietly sending the password in the
            // clear. Failing is the outcome to prefer, and the sentence says
            // exactly what to change if the server really has no TLS.
            Note::OpportunisticTls => f.write_str(
                "FileZilla had this as plain FTP, which encrypts only if the server offers it — \
                 imported as ftps://, which requires it. If that server has no TLS the \
                 connection will fail rather than fall back; edit the bookmark to ftp:// if you \
                 mean to send it in the clear",
            ),
        }
    }
}

/// Why a site was not imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// A protocol Owlery does not speak. Named, never numbered.
    NotSpoken(String),
    /// Implicit FTPS — see [`Kind::ImplicitFtps`] for why this one gets its own
    /// sentence rather than being one more unspoken protocol.
    ImplicitFtps,
    /// Nothing to connect to.
    NoHostName,
    /// The supplied fields would change meaning when read back, or expose
    /// credentials. Never include the original address in this message.
    InvalidAddress,
    /// That name is already in the ssh_config, and the config wins.
    AlreadyInConfig(String),
    /// That server is already in the sidebar. The address is the identity, not
    /// the name: two rows may be called anything, but one address is one
    /// server, and a second row for it would be a duplicate the user then has
    /// to keep in step by hand.
    AlreadyBookmarked(String),
    /// A field that cannot be written into an ssh_config as one value: a line
    /// break, a control character, or a space where ssh reads one as the end of
    /// the value. Names the field, never repeats its text.
    Unwritable(&'static str),
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Why::NotSpoken(p) => write!(f, "it is {p}, and Owlery speaks SFTP, FTP and FTPS"),
            Why::ImplicitFtps => f.write_str(
                "it is FTPS with TLS from the first byte (usually port 990), which Owlery does \
                 not do — RFC 4217 replaced it with AUTH TLS. Most servers offering it also \
                 take explicit TLS on port 21: try ftps://user@host in the address bar",
            ),
            Why::NoHostName => f.write_str("it has no host name"),
            Why::InvalidAddress => f.write_str(
                "check the host, username and port in the original site. Keep passwords out of these fields",
            ),
            Why::Unwritable(field) => write!(
                f,
                "its {field} has a line break, a control character or a space in it, which \
                 would not stay one value in an ssh config"
            ),
            Why::AlreadyInConfig(alias) => {
                write!(f, "the SSH name {alias} is already in use")
            }
            Why::AlreadyBookmarked(address) => {
                write!(f, "you already have a bookmark for {address}")
            }
        }
    }
}

/// Where one imported site is going to land.
///
/// Two destinations, because Owlery has two places that can hold a server and
/// they are not interchangeable: `ssh_config` is a file other tools read, and
/// the sidebar is a list only this app reads. Which one a site gets is a
/// consequence of [`Kind`] and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// A `Host` block appended to the user's ssh_config.
    SshConfig,
    /// A row in the bookmark sidebar, holding a canonical FTP address.
    ///
    /// The address is rendered by `owlery_transport::FtpAddress` rather than
    /// formatted here, because that spelling is also the *key*: the daemon
    /// caches one connection per host string and `Secrets` files the password
    /// under it, so two spellings of one server would be two sessions and two
    /// prompts.
    Bookmark { address: String },
}

/// A site that will be written, and what to say about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    /// The ssh_config `Host` name. Derived from [`Site::name`], made safe for a
    /// config token, and made unique.
    ///
    /// A bookmark keeps its own name — see [`Planned::shown_name`] — because a
    /// sidebar row is a label a human reads and has none of the constraints an
    /// `ssh_config` token has. The slug is still computed for it, so that the
    /// "already there" check can ask both questions about every site.
    pub alias: String,
    pub site: Site,
    pub notes: Vec<Note>,
    pub destination: Destination,
}

impl Planned {
    /// Show the actual endpoint so people comparing two sites at the
    /// same address can tell which account and port they are adding.
    #[must_use]
    pub fn endpoint(&self) -> String {
        if let Destination::Bookmark { address } = &self.destination {
            return address.clone();
        }
        let mut endpoint = self.site.host.trim().to_owned();
        if let Some(user) = self.site.user.as_deref().filter(|s| !s.is_empty()) {
            endpoint = format!("{user}@{endpoint}");
        }
        if let Some(port) = self.site.port.filter(|p| *p != 22) {
            endpoint.push_str(&format!(" · port {port}"));
        }
        endpoint
    }

    /// What this site will be called where it lands.
    ///
    /// A `Host` token for the config, and the user's own name for a bookmark —
    /// spaces, capitals and all. `slug` exists because `Host` patterns are
    /// whitespace-separated and `*` is a wildcard; a sidebar row is a string in
    /// a JSON file and has neither problem, so flattening "Old Web Host" to
    /// `old-web-host` there would be a constraint borrowed from a file it is
    /// not going into.
    #[must_use]
    pub fn shown_name(&self) -> &str {
        match self.destination {
            Destination::SshConfig => &self.alias,
            Destination::Bookmark { .. } => &self.site.name,
        }
    }
}

/// A site that will not be written, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub name: String,
    pub why: Why,
}

/// One sidebar row an import would add, with the machine-specific half left
/// to the caller. See [`Plan::to_bookmarks`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedBookmark<'a> {
    /// What the row is called — the user's own name, spaces and capitals kept.
    pub name: &'a str,
    /// The sidebar folder to file it in, from the folder it was in over there.
    pub group: Option<&'a str>,
    /// The canonical `ftp://` or `ftps://` address.
    pub address: &'a str,
}

/// Everything an import would do, decided before anything is written.
///
/// Computed and shown *before* the user agrees, for the same reason the transfer
/// conflict dialog checks destinations before queueing anything: an import that
/// reports what it did after doing it is one the user can only undo by hand, in
/// a file they may not have known was being edited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub source: Source,
    pub add: Vec<Planned>,
    pub skipped: Vec<Skipped>,
}

impl Plan {
    /// The sites that become `Host` blocks.
    pub fn to_config(&self) -> impl Iterator<Item = &Planned> {
        self.add
            .iter()
            .filter(|p| p.destination == Destination::SshConfig)
    }

    /// The sites that become sidebar rows.
    ///
    /// Not `Bookmark`s: the two fields those also carry — where each pane opens
    /// — are facts about *this machine*, and this module is pure. The caller
    /// fills them in; `connect::run_import` is the one that does.
    #[must_use]
    pub fn to_bookmarks(&self) -> Vec<PlannedBookmark<'_>> {
        self.add
            .iter()
            .filter_map(|p| match &p.destination {
                Destination::Bookmark { address } => {
                    // FileZilla's folders are already in the name, as `Work/prod`
                    // (see `walk_filezilla`), and the sidebar has folders of its
                    // own — so the site arrives filed where its owner filed it
                    // rather than in one flat heap. The sidebar's groups are flat
                    // and FileZilla's nest, so `A/B/prod` becomes a group
                    // literally called `A/B`: one level of structure lost, said
                    // in a name the user will recognise, and no row misfiled.
                    let (group, name) = match p.site.name.rsplit_once('/') {
                        Some((prefix, leaf)) if !leaf.is_empty() => (Some(prefix), leaf),
                        _ => (None, p.site.name.as_str()),
                    };
                    Some(PlannedBookmark {
                        name,
                        group,
                        address,
                    })
                }
                Destination::SshConfig => None,
            })
            .collect()
    }

    /// How many saved passwords were found and left behind.
    #[must_use]
    pub fn passwords_found(&self) -> usize {
        self.add
            .iter()
            .filter(|p| p.notes.contains(&Note::PasswordNotImported))
            .count()
    }

    /// One line for the button and the heading.
    #[must_use]
    pub fn summary(&self) -> String {
        if self.add.is_empty() && self.skipped.is_empty() {
            return format!("No {} sites found.", self.source);
        }
        let sites = |n: usize| if n == 1 { "site" } else { "sites" };
        let mut parts = vec![format!("{} {}", self.add.len(), sites(self.add.len()))];
        // Two destinations means the count alone no longer says what will
        // happen, and the two are not the same act: one appends to a file other
        // tools read, the other adds a row only this app sees. A user agreeing
        // to "12 sites" is entitled to know it is really "9 hosts and 3
        // bookmarks" before they agree to it.
        let bookmarks = self.to_bookmarks().len();
        if bookmarks > 0 {
            parts.push(if bookmarks == self.add.len() {
                "all as FTP bookmarks".to_owned()
            } else if bookmarks == 1 {
                "1 as an FTP bookmark".to_owned()
            } else {
                format!("{bookmarks} as FTP bookmarks")
            });
        }
        if !self.skipped.is_empty() {
            parts.push(format!("{} skipped", self.skipped.len()));
        }
        let passwords = self.passwords_found();
        if passwords > 0 {
            // Said in the summary, not only in the detail: it is the one part of
            // an import that is about the user's credentials, and burying it
            // under a fold is how a promise stops being visible.
            parts.push(format!(
                "{passwords} saved {} not imported",
                if passwords == 1 {
                    "password"
                } else {
                    "passwords"
                }
            ));
        }
        format!("{} from {}", parts.join(", "), self.source)
    }
}

/// The dialog's headline, over a whole set of plans.
///
/// Here rather than in the widget, and unit-tested, because it is the sentence
/// the user is agreeing to: it has to say what will be *touched*, and an
/// import now touches two different things. "Add 12 sites to your ssh config"
/// over a set that is nine hosts and three bookmarks would name a file half of
/// them are not going into.
#[must_use]
pub fn headline(plans: &[Plan]) -> String {
    let hosts: usize = plans.iter().map(|p| p.to_config().count()).sum();
    let rows: usize = plans.iter().map(|p| p.to_bookmarks().len()).sum();
    let sites =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    match (hosts, rows) {
        (0, 0) => "Nothing to import".to_owned(),
        (0, r) => format!(
            "Add {} to your sidebar",
            sites(r, "FTP bookmark", "FTP bookmarks")
        ),
        (h, 0) => format!("Add {} to your SSH config", sites(h, "site", "sites")),
        (h, r) => format!(
            "Add {} and {}",
            sites(h, "SSH host", "SSH hosts"),
            sites(r, "FTP bookmark", "FTP bookmarks")
        ),
    }
}

/// The sentence under [`headline`]: where they go and what is left alone.
///
/// Two halves, each said only when it applies. The config half names the file
/// and promises nothing in it changes, because that is a file the user has very
/// likely edited by hand. The sidebar half says why FTP goes somewhere else —
/// otherwise "some of these became bookmarks" reads as an arbitrary split.
#[must_use]
pub fn explanation(plans: &[Plan]) -> String {
    let hosts = plans.iter().any(|p| p.to_config().next().is_some());
    let rows = plans.iter().any(|p| !p.to_bookmarks().is_empty());
    let mut said = Vec::new();
    if hosts {
        said.push(
            "Owlery appends SFTP hosts to your SSH config and leaves existing entries unchanged.",
        );
    }
    if rows {
        said.push("FTP and FTPS sites become bookmarks in your sidebar.");
    }
    said.join(" ")
}

/// Turn a site's name into something that can be an ssh_config `Host` token.
///
/// `Host` patterns are whitespace-separated, so a name with a space in it would
/// silently become *two* host patterns — "My Site" would define a host called
/// `My` and another called `Site`, both pointing at the same server. Anything
/// outside a conservative set becomes a hyphen for the same reason: `*` and `?`
/// are wildcards, and a site called `prod*` would match hosts nobody meant.
#[must_use]
pub fn slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        // A name made entirely of punctuation is still a site the user had.
        // Losing it silently would be worse than giving it a dull name.
        "site".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// `alias`, or `alias-2`, `alias-3`… until it is not taken.
///
/// The same shape as "keep both" in `transfer_plan`, and for the same reason:
/// names already claimed *within this import* count as taken alongside the ones
/// in the config, or two FileZilla folders each holding a "prod" would both
/// render as `prod` and the second would shadow the first.
fn unique(alias: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(alias) {
        return alias.to_owned();
    }
    (2..)
        .map(|n| format!("{alias}-{n}"))
        .find(|candidate| !taken.contains(candidate))
        .unwrap_or_else(|| alias.to_owned())
}

/// What the machine already has, so a plan can say "you already have this"
/// rather than proposing a duplicate.
///
/// A struct rather than two more arguments because the two lists answer the
/// same question about different destinations, and a caller that passed them
/// the wrong way round would get a plan that silently proposed duplicates of
/// everything. Both are passed *in* rather than read here, which is what keeps
/// [`plan`] a pure function of its inputs — the whole reason its interesting
/// cases are unit tests and not something you have to install FileZilla to see.
#[derive(Debug, Clone, Copy, Default)]
pub struct Existing<'a> {
    /// `Host` names already defined in the user's ssh_config.
    pub aliases: &'a [String],
    /// Host strings already in the bookmark sidebar. Canonically spelled, the
    /// way `FtpAddress::render` writes them, because that is what they are
    /// compared against.
    pub bookmarked: &'a [String],
}

/// Reserve names across the whole review. In particular FileZilla and
/// PuTTY can both know a site by the same name but at different addresses.
/// Two Host blocks with that name would silently use the first one's values.
#[must_use]
pub fn plan_sources(sources: Vec<(Source, Vec<Site>)>, existing: Existing<'_>) -> Vec<Plan> {
    let mut aliases = existing.aliases.to_vec();
    let mut bookmarked = existing.bookmarked.to_vec();
    let mut plans = Vec::new();
    for (source, sites) in sources {
        let next = plan(
            source,
            sites,
            Existing {
                aliases: &aliases,
                bookmarked: &bookmarked,
            },
        );
        aliases.extend(next.to_config().map(|host| host.alias.clone()));
        bookmarked.extend(next.to_bookmarks().iter().map(|row| row.address.to_owned()));
        plans.push(next);
    }
    plans
}

/// The address an FTP site is imported as, canonically spelled.
///
/// Built by handing `owlery_transport::FtpAddress` the pieces and asking it to
/// render, rather than formatting a URL here: that module is the one place a
/// host string with a scheme is written or read (invariant 12), and a second
/// spelling of one server is a second connection, a second password prompt and
/// a bookmark that never matches the tab it opened.
fn ftp_address(site: &Site, encrypted: bool) -> Option<String> {
    let address = owlery_transport::FtpAddress {
        host: site.host.trim().to_owned(),
        port: site.port.unwrap_or(owlery_transport::FTP_DEFAULT_PORT),
        // `anonymous` is what an FTP address means by no user, and it is what
        // `FtpAddress::parse` fills in for one; saying it here keeps the
        // rendered string identical to the one a user could have typed.
        user: match site.user.as_deref().map(str::trim) {
            Some(u) if !u.is_empty() => u.to_owned(),
            _ => "anonymous".to_owned(),
        },
        encrypted,
    };
    let rendered = address.render();
    // A colon can turn a password into part of a bookmark. An @ in a host
    // can change both the user and the destination when the bookmark opens.
    (owlery_transport::FtpAddress::parse(&rendered).ok()?? == address).then_some(rendered)
}

/// The first field of `site` that cannot go into an ssh_config as one value.
///
/// The file being imported is often somebody else's, and every line `render`
/// writes is a directive in the user's own config. A host name holding
/// `&#10;    ProxyCommand …` used to arrive as a second line, which ssh then ran
/// on the next connection; `&#10;Host *` would have reached every host. A host
/// or user name with a space in it would have become two words, the second
/// read as garbage or, for some directives, as another argument. So a host or
/// user name may contain no whitespace, control character, quote or `#`, and
/// may not begin with `-`. A key path may contain spaces (it is quoted) but no
/// control character or double quote.
///
/// Also refused in a host or user name, since 2026-12-09: `'` and `\`, which
/// are quoting to ssh's argument splitter (an unmatched `'` made ssh reject
/// the *whole* config, "invalid quotes", so every host stopped working), and
/// `%`, which starts a token. None of them belongs in a host or user name.
fn unwritable(site: &Site) -> Option<&'static str> {
    let word = |s: &str| {
        !s.starts_with('-')
            && !s.chars().any(|c| {
                c.is_whitespace() || c.is_control() || matches!(c, '"' | '#' | '\'' | '\\' | '%')
            })
    };
    if !word(site.host.trim()) {
        return Some("host name");
    }
    if site.user.as_deref().is_some_and(|u| !word(u)) {
        return Some("user name");
    }
    if site
        .key_file
        .as_deref()
        .is_some_and(|k| k.chars().any(|c| c.is_control() || c == '"'))
    {
        return Some("key file");
    }
    None
}

/// A path for an `IdentityFile` line, written so ssh reads back exactly it.
///
/// Quoted unless it is plain, because a `'` outside quotes opens one, and an
/// unmatched one made ssh reject the whole config. Inside the quotes `\\` is ssh's escape
/// for a backslash, and `%%` its escape for a `%`, which `IdentityFile`
/// otherwise expands as a token (`%d` is the home directory). [`unwritable`]
/// has already refused the one character quotes cannot hold, `"`.
fn config_value(value: &str) -> String {
    // The common case stays as a person would write it.
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-~+@:,=".contains(c))
    {
        return value.to_owned();
    }
    let escaped = value.replace('\\', "\\\\").replace('%', "%%");
    format!("\"{escaped}\"")
}

/// Decide what an import would do, given the sites found and what the machine
/// already has.
#[must_use]
pub fn plan(source: Source, sites: Vec<Site>, existing: Existing<'_>) -> Plan {
    let mut taken: HashSet<String> = existing.aliases.iter().map(|a| a.to_lowercase()).collect();
    let mut addresses: HashSet<String> = existing.bookmarked.iter().cloned().collect();
    let mut add = Vec::new();
    let mut skipped = Vec::new();

    for site in sites {
        // Whether we speak it at all, before anything else: a site we cannot
        // reach has no destination, and asking the other questions about it
        // would only produce a more detailed way of saying no.
        match &site.kind {
            Kind::Other(protocol) => {
                skipped.push(Skipped {
                    name: site.name.clone(),
                    why: Why::NotSpoken(protocol.clone()),
                });
                continue;
            }
            Kind::ImplicitFtps => {
                skipped.push(Skipped {
                    name: site.name.clone(),
                    why: Why::ImplicitFtps,
                });
                continue;
            }
            Kind::Sftp | Kind::Ftp { .. } => {}
        }
        if site.host.trim().is_empty() {
            skipped.push(Skipped {
                name: site.name.clone(),
                why: Why::NoHostName,
            });
            continue;
        }
        // FileZilla uses the host as the label when there is no Name.
        // A rejected address must not be echoed through that fallback.
        let invalid_address = || Skipped {
            name: "Invalid site".to_owned(),
            why: Why::InvalidAddress,
        };
        if site.port == Some(0)
            || site.host.contains('@')
            || site.user.as_ref().is_some_and(|user| user.contains(':'))
        {
            skipped.push(invalid_address());
            continue;
        }
        if let Some(field) = unwritable(&site) {
            skipped.push(Skipped {
                name: site.name.clone(),
                why: Why::Unwritable(field),
            });
            continue;
        }

        let mut notes = Vec::new();
        if site.had_password {
            notes.push(Note::PasswordNotImported);
        }

        let (alias, destination) = match site.kind {
            Kind::Ftp {
                encrypted,
                opportunistic,
            } => {
                if opportunistic {
                    notes.push(Note::OpportunisticTls);
                }
                let Some(address) = ftp_address(&site, encrypted) else {
                    skipped.push(invalid_address());
                    continue;
                };
                // The address is the identity, so this is the bookmark
                // equivalent of "the config wins": a server already in the
                // sidebar keeps the row the user has, under the name and in
                // the folder they gave it.
                if addresses.contains(&address) {
                    skipped.push(Skipped {
                        name: site.name.clone(),
                        why: Why::AlreadyBookmarked(address),
                    });
                    continue;
                }
                addresses.insert(address.clone());
                // A slug even though nothing writes it: `alias` is what the
                // dialog sorts and de-duplicates on, and leaving it empty for
                // half the rows would make those two things behave differently
                // depending on which destination a site happened to have.
                (slug(&site.name), Destination::Bookmark { address })
            }
            // Unreachable for the other two, which `continue`d above; written
            // as the SFTP arm rather than a catch-all so that adding a `Kind`
            // is a compile error here instead of a site silently becoming a
            // `Host` block.
            Kind::Sftp | Kind::Other(_) | Kind::ImplicitFtps => {
                let wanted = slug(&site.name);
                // The config wins. Somebody who has already got a host by this
                // name has either imported it before or written it themselves,
                // and overwriting either would be this feature editing work it
                // did not do.
                if taken.contains(&wanted) {
                    skipped.push(Skipped {
                        name: site.name.clone(),
                        why: Why::AlreadyInConfig(wanted),
                    });
                    continue;
                }
                let alias = unique(&wanted, &taken);
                taken.insert(alias.clone());
                if let Some(key) = &site.key_file {
                    if key.to_lowercase().ends_with(".ppk") {
                        notes.push(Note::PpkKey(key.clone()));
                    }
                }
                (alias, Destination::SshConfig)
            }
        };

        add.push(Planned {
            alias,
            site,
            notes,
            destination,
        });
    }

    Plan {
        source,
        add,
        skipped,
    }
}

/// The text to append to the user's ssh_config.
///
/// Ends with a newline and begins with one, so appending to a file that does or
/// does not end in a newline produces a valid config either way — a `Host` line
/// welded onto the end of the previous line is a config that fails to parse, and
/// it would be *our* fault in *their* file.
#[must_use]
pub fn render(plan: &Plan, today: &str) -> String {
    let mut out = String::new();
    // Only the half that belongs in a config. An import can now be entirely
    // bookmarks, and a header comment above no blocks would be Owlery writing
    // into the user's ssh_config to announce that it wrote nothing there.
    if plan.to_config().next().is_none() {
        return out;
    }
    out.push_str(&format!(
        "\n# Imported from {} by Owlery on {today}.\n\
         # Ordinary ssh config from here on: `ssh <name>` and `scp` work too, and\n\
         # editing or deleting any of it is yours to do — Owlery only ever appends.\n",
        plan.source
    ));
    if plan
        .to_config()
        .any(|p| p.notes.contains(&Note::PasswordNotImported))
    {
        out.push_str(
            "# Saved passwords in the source file were NOT copied here. Owlery asks, and\n\
             # stores a password only in your keyring and only if you tick the box.\n",
        );
    }
    for planned in plan.to_config() {
        out.push_str(&format!("\nHost {}\n", planned.alias));
        out.push_str(&format!("    HostName {}\n", planned.site.host.trim()));
        if let Some(port) = planned.site.port {
            // Written only when it is not the default, so an imported block
            // reads like one a person would write.
            if port != 22 {
                out.push_str(&format!("    Port {port}\n"));
            }
        }
        if let Some(user) = &planned.site.user {
            if !user.is_empty() {
                out.push_str(&format!("    User {user}\n"));
            }
        }
        if let Some(key) = &planned.site.key_file {
            // A `.ppk` is commented rather than dropped: silently losing the one
            // fact that says *which* key this host uses would leave the user
            // guessing, and an IdentityFile ssh cannot read would make the host
            // fail rather than fall back to the agent.
            if key.to_lowercase().ends_with(".ppk") {
                out.push_str(&format!(
                    "    # PuTTY key, unreadable by ssh — convert it and uncomment:\n\
                     \x20   # IdentityFile {}\n",
                    config_value(key)
                ));
            } else if !key.is_empty() {
                out.push_str(&format!("    IdentityFile {}\n", config_value(key)));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// FileZilla
// ---------------------------------------------------------------------------

/// FileZilla's protocol numbers, from its own `ServerProtocol` enum.
///
/// The values are verified against FileZilla's `src/include/server.h` across
/// 3.24, 3.52, 3.63, 3.68 and 3.71, where they are byte-identical and carry the
/// comment *"Never change any existing values or user's saved sites will become
/// corrupted"* — so this table is safe to write down, and the enum only ever
/// grows at the end. `sitemanager.xml` stores the raw integer with no name
/// beside it, which is why getting the numbering right is the whole job.
///
/// **This was wrong for everything from 5 up until 2026-09-06**: 5 was read as
/// insecure FTP when 5 is HTTPS and 6 is `INSECURE_FTP`. It mattered in exactly
/// the direction that matters — a site the user had explicitly set to *plain
/// FTP* reported as "protocol 6", and an HTTPS site reported as plain FTP.
///
/// Three of the four FTP flavours are things we can now open, so they are no
/// longer named in order to be refused; the fourth is named so the refusal can
/// say what to try instead. Everything else is still named rather than
/// numbered, because "skipped: it is 12" tells a user nothing they can act on.
fn filezilla_kind(raw: &str) -> Kind {
    match raw.trim() {
        // Empty is the same as absent, and FileZilla's own reader parses an
        // absent `<Protocol>` as 0. Matching that is better than inventing a
        // third answer for a file it wrote.
        "0" | "" => Kind::Ftp {
            encrypted: true,
            opportunistic: true,
        },
        "1" => Kind::Sftp,
        "2" => Kind::Other("HTTP".to_owned()),
        "3" => Kind::ImplicitFtps,
        "4" => Kind::Ftp {
            encrypted: true,
            opportunistic: false,
        },
        "5" => Kind::Other("HTTPS".to_owned()),
        "6" => Kind::Ftp {
            encrypted: false,
            opportunistic: false,
        },
        "7" => Kind::Other("Amazon S3".to_owned()),
        "8" | "22" => Kind::Other("Storj".to_owned()),
        "9" => Kind::Other("WebDAV".to_owned()),
        "10" => Kind::Other("Azure Files".to_owned()),
        "11" => Kind::Other("Azure Blob Storage".to_owned()),
        "12" => Kind::Other("OpenStack Swift".to_owned()),
        "13" | "23" => Kind::Other("Google Cloud Storage".to_owned()),
        "14" => Kind::Other("Google Drive".to_owned()),
        "15" => Kind::Other("Dropbox".to_owned()),
        "16" => Kind::Other("OneDrive".to_owned()),
        "17" => Kind::Other("Backblaze B2".to_owned()),
        "18" => Kind::Other("Box".to_owned()),
        "19" => Kind::Other("WebDAV over plain HTTP".to_owned()),
        "20" => Kind::Other("Rackspace".to_owned()),
        "21" => Kind::Other("Storj".to_owned()),
        "24" => Kind::Other("Cloudflare R2".to_owned()),
        // A number from a FileZilla newer than this table. Numbered because
        // that is genuinely all we know, and saying so beats guessing at a
        // name — the enum appends, so the next value will be a service nobody
        // here has heard of.
        other => Kind::Other(format!("protocol {other}")),
    }
}

/// Read `sitemanager.xml`.
///
/// Folders become part of the name — `Work/prod` — so that two sites called
/// `prod` in different folders do not collide into one alias, which is exactly
/// the arrangement a person with a staging and a production server has.
///
/// # Errors
/// Returns the parser's message when the file is not XML we can read. A
/// half-imported config would be worse than none.
pub fn from_filezilla(xml: &str) -> Result<Vec<Site>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    let mut sites = Vec::new();
    if let Some(servers) = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "Servers")
    {
        walk_filezilla(servers, "", &mut sites);
    }
    Ok(sites)
}

fn walk_filezilla(node: roxmltree::Node<'_, '_>, prefix: &str, out: &mut Vec<Site>) {
    for child in node.children().filter(roxmltree::Node::is_element) {
        match child.tag_name().name() {
            "Folder" => {
                // A folder's own name is its first text child, sitting among the
                // `<Server>` elements rather than in an attribute.
                let label = child
                    .children()
                    .filter(roxmltree::Node::is_text)
                    .filter_map(|t| t.text())
                    .map(str::trim)
                    .find(|t| !t.is_empty())
                    .unwrap_or("folder");
                let nested = if prefix.is_empty() {
                    label.to_owned()
                } else {
                    format!("{prefix}/{label}")
                };
                walk_filezilla(child, &nested, out);
            }
            "Server" => {
                if let Some(site) = filezilla_server(child, prefix) {
                    out.push(site);
                }
            }
            _ => {}
        }
    }
}

fn filezilla_server(node: roxmltree::Node<'_, '_>, prefix: &str) -> Option<Site> {
    let field = |name: &str| {
        node.children()
            .find(|n| n.is_element() && n.tag_name().name() == name)
            .and_then(|n| n.text())
            .map(str::trim)
            .map(str::to_owned)
    };

    let label = field("Name").filter(|n| !n.is_empty()).or_else(|| {
        // FileZilla names every site, but a hand-edited file might not. Falling
        // back to the host keeps it importable instead of dropping it.
        field("Host")
    })?;
    let name = if prefix.is_empty() {
        label
    } else {
        format!("{prefix}/{label}")
    };

    Some(Site {
        name,
        host: field("Host").unwrap_or_default(),
        port: field("Port")
            .filter(|p| !p.is_empty())
            .map(|p| p.parse().unwrap_or(0)),
        user: field("User").filter(|u| !u.is_empty()),
        key_file: field("Keyfile").filter(|k| !k.is_empty()),
        kind: filezilla_kind(&field("Protocol").unwrap_or_default()),
        // Either a `<Pass>` element with something in it, or a Logontype that
        // says a password is stored. Both are "there is a credential in this
        // file", which is all we report and all we act on.
        had_password: field("Pass").is_some_and(|p| !p.is_empty()),
    })
}

// ---------------------------------------------------------------------------
// PuTTY
// ---------------------------------------------------------------------------

/// Decode a PuTTY session filename.
///
/// PuTTY percent-encodes the characters it cannot put in a filename, so a
/// session called `web server` is stored as `web%20server`. Decoding it back is
/// what makes the imported alias resemble the name the user chose.
#[must_use]
pub fn putty_session_name(filename: &str) -> String {
    let bytes = filename.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Read one PuTTY session file (`~/.putty/sessions/<name>`).
///
/// Plain `Key=Value` lines. `name` comes from the filename, which is the only
/// place PuTTY records what the session is called.
#[must_use]
pub fn from_putty_session(name: &str, body: &str) -> Site {
    let mut host = String::new();
    let mut port = None;
    let mut user = None;
    let mut key_file = None;
    let mut protocol = None;

    for line in body.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "HostName" => host = value.to_owned(),
            "PortNumber" if !value.is_empty() => port = Some(value.parse().unwrap_or(0)),
            "UserName" if !value.is_empty() => user = Some(value.to_owned()),
            "PublicKeyFile" if !value.is_empty() => key_file = Some(value.to_owned()),
            "Protocol" if !value.is_empty() => protocol = Some(value.to_ascii_lowercase()),
            _ => {}
        }
    }

    // PuTTY is a terminal first, so most sessions are `ssh` and a few are
    // `telnet`, `rlogin` or `serial`. Only the ssh ones can carry SFTP, and
    // none of them can be FTP — PuTTY does not speak it — so there is no
    // bookmark case on this side.
    let kind = match protocol.as_deref() {
        Some("ssh") | None => Kind::Sftp,
        Some(other) => Kind::Other(other.to_owned()),
    };

    Site {
        name: name.to_owned(),
        host,
        port,
        user,
        key_file,
        kind,
        // PuTTY does not save passwords in its session files at all, which is
        // worth stating: there is nothing here to leave behind.
        had_password: false,
    }
}

// ---------------------------------------------------------------------------
// Finding the files, and writing the result
// ---------------------------------------------------------------------------

use std::io;
use std::path::{Path, PathBuf};

/// `~/.config/filezilla/sitemanager.xml`, if it is there.
#[must_use]
pub fn filezilla_path() -> Option<PathBuf> {
    let dirs = directories::BaseDirs::new()?;
    filezilla_in(
        dirs.config_dir(),
        dirs.home_dir(),
        Path::new("/.flatpak-info").is_file(),
    )
}

fn filezilla_in(config: &Path, home: &Path, flatpak: bool) -> Option<PathBuf> {
    let relative = "filezilla/sitemanager.xml";
    let path = config.join(relative);
    if path.is_file() {
        return Some(path);
    }
    // In a Flatpak XDG_CONFIG_HOME names Owlery's own sandbox, while a
    // native FileZilla keeps its profiles in the user's desktop config.
    let native = home.join(".config").join(relative);
    (flatpak && native.is_file()).then_some(native)
}

/// `~/.putty/sessions`, if it is there.
///
/// PuTTY on Linux keeps one file per session in a plain directory; the Windows
/// build keeps them in the registry, which is not a thing this reads and not a
/// thing a Linux-only app has to care about.
#[must_use]
pub fn putty_dir() -> Option<PathBuf> {
    let dir = directories::BaseDirs::new()?
        .home_dir()
        .join(".putty/sessions");
    dir.is_dir().then_some(dir)
}

/// Read every session PuTTY has saved.
///
/// A session that cannot be read is skipped rather than failing the import: one
/// unreadable file out of forty should cost that one file, the same way a torn
/// line in the journal costs one entry and not the history.
#[must_use]
pub fn read_putty(dir: &Path) -> Vec<Site> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut sites: Vec<Site> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().is_file())
        .filter_map(|e| {
            let body = std::fs::read_to_string(e.path()).ok()?;
            let name = putty_session_name(&e.file_name().to_string_lossy());
            Some(from_putty_session(&name, &body))
        })
        .collect();
    // read_dir order is whatever the filesystem says, which would make the
    // report — and the aliases that get a `-2` suffix — differ between runs on
    // the same machine.
    sites.sort_by(|a, b| a.name.cmp(&b.name));
    sites
}

/// Append `text` to the ssh_config at `path`, creating it if it is not there.
///
/// Recheck names after the user has reviewed them. Append all the sources
/// together so a later collision cannot leave a partial set of host blocks.
///
/// # Errors
/// An alias was taken during review or the config could not be written.
pub fn append_reviewed(path: &Path, plans: &[Plan], today: &str) -> io::Result<usize> {
    let mut hosts = plans.iter().flat_map(Plan::to_config).peekable();
    if hosts.peek().is_none() {
        return Ok(0);
    }
    let taken = owlery_transport::hosts::aliases(path)
        .into_iter()
        .map(|s| s.to_lowercase())
        .collect::<HashSet<_>>();
    let mut count = 0;
    for host in hosts {
        if taken.contains(&host.alias.to_lowercase()) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("The SSH name {} was added during review. Reopen Import sites to check the changes.", host.alias),
            ));
        }
        count += 1;
    }
    let text = plans.iter().map(|p| render(p, today)).collect::<String>();
    append_to_config(path, &text)?;
    Ok(count)
}

/// Append, never rewrite — the same rule as `known_hosts`, and for the same
/// reason: it is the user's file, other tools read it, and a config Owlery
/// rewrote is one the user can no longer be sure of. Creating a missing file is
/// safe for the same reason appending is: there is nothing to lose.
///
/// # Errors
/// Whatever the filesystem said. The caller reports it rather than half-writing.
pub fn append_to_config(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if text.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .mode(0o600)
        .append(true)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    // The config is the only record that these hosts exist. A power cut between
    // the write and the flush would leave the user believing an import happened.
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatpak_can_find_native_filezilla_without_bypassing_explicit_config() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".var/app/io.owlery.Owlery/config");
        let native = home.path().join(".config/filezilla/sitemanager.xml");
        let private = config.join("filezilla/sitemanager.xml");
        std::fs::create_dir_all(native.parent().unwrap()).unwrap();
        std::fs::write(&native, b"<FileZilla3/>").unwrap();
        assert_eq!(filezilla_in(&config, home.path(), false), None);
        assert_eq!(filezilla_in(&config, home.path(), true), Some(native));
        std::fs::create_dir_all(private.parent().unwrap()).unwrap();
        std::fs::write(&private, b"<FileZilla3/>").unwrap();
        assert_eq!(filezilla_in(&config, home.path(), true), Some(private));
    }

    const SITEMANAGER: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<FileZilla3 version="3.66.4" platform="*nix">
  <Servers>
    <Server>
      <Host>sftp.example.com</Host>
      <Port>2222</Port>
      <Protocol>1</Protocol>
      <User>deploy</User>
      <Pass encoding="base64">aHVudGVyMg==</Pass>
      <Name>My Site</Name>
    </Server>
    <Server>
      <Host>ftp.example.com</Host>
      <Port>21</Port>
      <Protocol>0</Protocol>
      <Name>Old Host</Name>
    </Server>
    <Server>
      <Host>legacy.example.com</Host>
      <Port>21</Port>
      <Protocol>6</Protocol>
      <User>ftpuser</User>
      <Name>Legacy Box</Name>
    </Server>
    <Server>
      <Host>implicit.example.com</Host>
      <Port>990</Port>
      <Protocol>3</Protocol>
      <Name>Implicit</Name>
    </Server>
    <Server>
      <Host>cdn.example.com</Host>
      <Protocol>5</Protocol>
      <Name>The CDN</Name>
    </Server>
    <Folder expanded="1">Work
      <Server>
        <Host>prod.example.com</Host>
        <Port>22</Port>
        <Protocol>1</Protocol>
        <User>root</User>
        <Keyfile>/home/u/.ssh/id_ed25519</Keyfile>
        <Name>prod</Name>
      </Server>
      <Folder expanded="0">Staging
        <Server>
          <Host>staging.example.com</Host>
          <Protocol>1</Protocol>
          <Name>prod</Name>
        </Server>
      </Folder>
    </Folder>
  </Servers>
</FileZilla3>
"#;

    #[test]
    fn filezilla_sites_come_back_with_their_folders_in_the_name() {
        let sites = from_filezilla(SITEMANAGER).expect("parse");
        let names: Vec<&str> = sites.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "My Site",
                "Old Host",
                "Legacy Box",
                "Implicit",
                "The CDN",
                "Work/prod",
                "Work/Staging/prod"
            ],
            "folders are part of the name, or two sites called prod collide"
        );
        assert_eq!(sites[0].host, "sftp.example.com");
        assert_eq!(sites[0].port, Some(2222));
        assert_eq!(sites[0].user.as_deref(), Some("deploy"));
        // By name, not by index: the fixture grows as protocols are added, and
        // a test that has to be renumbered every time is one that will
        // eventually be renumbered wrongly.
        let prod = sites
            .iter()
            .find(|s| s.name == "Work/prod")
            .expect("the keyed site");
        assert_eq!(prod.key_file.as_deref(), Some("/home/u/.ssh/id_ed25519"));
    }

    #[test]
    fn a_saved_password_is_noticed_and_never_carried() {
        let sites = from_filezilla(SITEMANAGER).expect("parse");
        assert!(
            sites[0].had_password,
            "the base64 <Pass> is a saved password"
        );
        assert!(!sites[1].had_password);
        // The decisive property is structural: there is no field on `Site` that
        // could hold the password, so no amount of later editing can leak one
        // into a config file by accident.
        let plan = plan(Source::FileZilla, sites, Existing::default());
        let rendered = render(&plan, "2026-09-02");
        assert!(
            !rendered.contains("hunter2") && !rendered.contains("aHVudGVyMg"),
            "no form of the password may appear: {rendered}"
        );
        assert_eq!(plan.passwords_found(), 1);
    }

    #[test]
    fn anything_owlery_cannot_speak_is_skipped_by_name_and_reason() {
        let plan = plan(
            Source::FileZilla,
            from_filezilla(SITEMANAGER).expect("parse"),
            Existing::default(),
        );
        let skipped: Vec<String> = plan
            .skipped
            .iter()
            .map(|s| format!("{}: {}", s.name, s.why))
            .collect();
        assert_eq!(
            skipped.len(),
            2,
            "named and explained, not counted: {skipped:?}"
        );
        assert!(
            skipped[0].starts_with("Implicit: it is FTPS with TLS from the first byte"),
            "implicit FTPS gets the sentence that says what to try instead: {skipped:?}"
        );
        assert_eq!(
            skipped[1],
            "The CDN: it is HTTPS, and Owlery speaks SFTP, FTP and FTPS"
        );
    }

    #[test]
    fn filezillas_protocol_numbers_are_its_own_and_five_is_not_six() {
        // Verified against FileZilla's `src/include/server.h`, which carries the
        // comment "Never change any existing values or user's saved sites will
        // become corrupted" and is byte-identical from 3.24 to 3.71. This was
        // wrong from 5 up until 2026-09-06: 5 was read as insecure FTP, so a
        // site the user had *explicitly* set to plain FTP came out as "protocol
        // 6" and an HTTPS site came out as plain FTP.
        assert_eq!(
            filezilla_kind("0"),
            Kind::Ftp {
                encrypted: true,
                opportunistic: true
            }
        );
        assert_eq!(
            filezilla_kind(""),
            filezilla_kind("0"),
            "absent is FileZilla's own 0"
        );
        assert_eq!(filezilla_kind("1"), Kind::Sftp);
        assert_eq!(filezilla_kind("2"), Kind::Other("HTTP".to_owned()));
        assert_eq!(filezilla_kind("3"), Kind::ImplicitFtps);
        assert_eq!(
            filezilla_kind("4"),
            Kind::Ftp {
                encrypted: true,
                opportunistic: false
            }
        );
        assert_eq!(filezilla_kind("5"), Kind::Other("HTTPS".to_owned()));
        assert_eq!(
            filezilla_kind("6"),
            Kind::Ftp {
                encrypted: false,
                opportunistic: false
            },
            "6 is INSECURE_FTP — the one the user chose on purpose"
        );
        assert_eq!(filezilla_kind("7"), Kind::Other("Amazon S3".to_owned()));
        // A value from a FileZilla newer than the table. Numbered, because a
        // guessed name would be worse than admitting we do not know.
        assert_eq!(filezilla_kind("99"), Kind::Other("protocol 99".to_owned()));
    }

    #[test]
    fn a_bad_ftp_address_does_not_reach_the_preview_or_bookmarks() {
        for (host, user, port) in [
            ("example.org", "alice:private-value", "21"),
            ("private-value@example.org", "alice", "21"),
            ("example.org", "alice", "0"),
            ("example.org", "alice", "65536"),
            ("example.org/folder", "alice", "21"),
        ] {
            let xml = format!(
                "<FileZilla3><Servers><Server><Host>{host}</Host><User>{user}</User>\
                 <Protocol>6</Protocol><Port>{port}</Port></Server></Servers></FileZilla3>"
            );
            let preview = plan(
                Source::FileZilla,
                from_filezilla(&xml).unwrap(),
                Existing::default(),
            );
            assert!(preview.add.is_empty());
            assert_eq!(preview.skipped.len(), 1);
            assert!(!format!("{preview:?}").contains("private-value"));
        }
    }

    #[test]
    fn an_ftp_site_becomes_a_bookmark_and_not_a_host_block() {
        let plan = plan(
            Source::FileZilla,
            from_filezilla(SITEMANAGER).expect("parse"),
            Existing::default(),
        );
        let rows = plan.to_bookmarks();
        assert_eq!(
            rows.iter().map(|r| r.address).collect::<Vec<_>>(),
            vec![
                // Protocol 0 is FileZilla's opportunistic FTP. Imported as the
                // encrypted one: the alternative is silently downgrading a site
                // that may have been encrypted every time it was used.
                "ftps://anonymous@ftp.example.com",
                // Protocol 6 is plain FTP chosen deliberately, so it stays plain.
                "ftp://ftpuser@legacy.example.com",
            ]
        );
        // The default port is left off by the canonical spelling — the same
        // string the user could have typed, because it is also the key the
        // password and the connection cache are filed under.
        assert!(rows.iter().all(|r| !r.address.contains(":21")));
        assert_eq!(
            rows.iter().map(|r| r.name).collect::<Vec<_>>(),
            vec!["Old Host", "Legacy Box"],
            "a sidebar row keeps the user's own name — slugging is an ssh_config rule"
        );
        // And none of them reach the config.
        let rendered = render(&plan, "2026-09-02");
        assert!(
            !rendered.contains("HostName ftp.example.com")
                && !rendered.contains("legacy.example.com"),
            "an FTP site has nowhere in ssh_config to live: {rendered}"
        );
    }

    #[test]
    fn opportunistic_ftp_says_that_the_import_changed_what_it_meant() {
        let plan = plan(
            Source::FileZilla,
            from_filezilla(SITEMANAGER).expect("parse"),
            Existing::default(),
        );
        let opportunistic = plan
            .add
            .iter()
            .find(|p| p.site.name == "Old Host")
            .expect("the protocol-0 site");
        assert!(
            opportunistic.notes.contains(&Note::OpportunisticTls),
            "the one place an import changes what a site meant has to be said out loud"
        );
        let deliberate = plan
            .add
            .iter()
            .find(|p| p.site.name == "Legacy Box")
            .expect("the protocol-6 site");
        assert!(
            !deliberate.notes.contains(&Note::OpportunisticTls),
            "nothing changed for a site that already said plain FTP"
        );
    }

    /// A site manager file is often someone else's ("here are our servers"),
    /// and what `render` writes goes into the user's ssh_config, where a line
    /// is a directive. A newline in a field must not become one.
    fn rendered(host: &str, user: &str, key: &str) -> String {
        let xml = format!(
            "<FileZilla3><Servers><Server><Host>{host}</Host><Port>22</Port>\
             <Protocol>1</Protocol><User>{user}</User><Keyfile>{key}</Keyfile>\
             <Name>Shared</Name></Server></Servers></FileZilla3>"
        );
        let plan = plan(
            Source::FileZilla,
            from_filezilla(&xml).expect("parse"),
            Existing {
                aliases: &[],
                bookmarked: &[],
            },
        );
        render(&plan, "2026-11-21")
    }

    /// Every directive `render` may write, so anything else is an injection.
    fn directives(config: &str) -> Vec<String> {
        config
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.split_whitespace().next().unwrap_or("").to_owned())
            .collect()
    }

    #[test]
    fn a_shared_site_file_cannot_write_its_own_ssh_directives() {
        for (host, user, key) in [
            ("example.com&#10;    ProxyCommand touch /tmp/owned", "u", ""),
            ("example.com", "u&#10;    ProxyCommand touch /tmp/owned", ""),
            (
                "example.com",
                "u",
                "/k&#10;    LocalCommand touch /tmp/owned",
            ),
            ("example.com", "u", "/k&#13;    ProxyCommand x"),
            ("example.com ProxyCommand x", "u", ""),
        ] {
            let config = rendered(host, user, key);
            for d in directives(&config) {
                assert!(
                    ["Host", "HostName", "Port", "User", "IdentityFile"].contains(&d.as_str()),
                    "{d:?} was written from {host:?} / {user:?} / {key:?}:\n{config}"
                );
            }
            for line in config.lines() {
                let words = line.split_whitespace().count();
                assert!(
                    line.trim_start().starts_with('#') || words <= 2,
                    "a value with spaces became extra words: {line:?}"
                );
            }
        }
    }

    #[test]
    fn ssh_reads_back_the_key_path_that_was_imported() {
        // Asked of ssh itself. `%` is a token in IdentityFile (`%d`, `%h`),
        // and a backslash or single quote is quoting to ssh's argument
        // splitter, so a path holding any of them named a different file
        // (2026-12-09).
        let dir = tempfile::tempdir().unwrap();
        for key in [
            "/home/u/100%d/id_ed25519",
            "/home/u/two\\\\backslashes/id",
            "/home/u/it's/id",
            "/home/u/My Keys/id_ed25519",
        ] {
            let config = rendered("example.com", "u", key);
            let alias = config
                .lines()
                .find_map(|l| l.strip_prefix("Host "))
                .expect("a host block")
                .to_owned();
            let file = dir.path().join("config");
            std::fs::write(&file, &config).unwrap();
            let Ok(out) = std::process::Command::new("ssh")
                .arg("-F")
                .arg(&file)
                .args(["-G", "--", &alias])
                .output()
            else {
                return; // no ssh here
            };
            let text = String::from_utf8_lossy(&out.stdout);
            let read = text
                .lines()
                .find_map(|l| l.strip_prefix("identityfile "))
                .unwrap_or_else(|| panic!("{key:?} gave no IdentityFile:\n{config}\n{text}"));
            // `-G` prints IdentityFile before expanding tokens, so a `%`
            // comes back still escaped; ssh's connect-time `%%` is one `%`.
            assert_eq!(read.replace("%%", "%"), key, "{config}");
        }
    }

    #[test]
    fn a_host_or_user_with_ssh_syntax_in_it_is_not_imported() {
        for (host, user) in [
            ("ex%hample.com", "u"),
            ("example.com", "u%d"),
            ("example.com", "it's"),
            ("ex\\ample.com", "u"),
        ] {
            let config = rendered(host, user, "");
            assert!(
                !config.contains("\nHost "),
                "{host:?} / {user:?}:\n{config}"
            );
        }
    }

    #[test]
    fn a_key_path_with_a_space_is_quoted_not_split() {
        let config = rendered("example.com", "u", "/home/u/My Keys/id_ed25519");
        assert!(
            config.contains("    IdentityFile \"/home/u/My Keys/id_ed25519\"\n"),
            "{config}"
        );
    }

    #[test]
    fn a_server_already_in_the_sidebar_keeps_the_row_the_user_has() {
        let plan = plan(
            Source::FileZilla,
            from_filezilla(SITEMANAGER).expect("parse"),
            Existing {
                aliases: &[],
                bookmarked: &["ftp://ftpuser@legacy.example.com".to_owned()],
            },
        );
        assert!(plan
            .to_bookmarks()
            .iter()
            .all(|r| r.address != "ftp://ftpuser@legacy.example.com"));
        assert!(
            plan.skipped
                .iter()
                .any(|s| s.why
                    == Why::AlreadyBookmarked("ftp://ftpuser@legacy.example.com".to_owned())),
            // The address is the identity, not the name: the user may have
            // renamed the row, and re-adding it under FileZilla's name would
            // give them two rows for one server to keep in step by hand.
            "and it says which server, so the user can see it is the one they have: {:?}",
            plan.skipped
        );
    }

    #[test]
    fn an_ftp_site_in_a_folder_is_filed_in_a_folder() {
        let sites = vec![Site {
            name: "Clients/Acme/Files".to_owned(),
            host: "files.acme.example".to_owned(),
            port: Some(2100),
            user: Some("acme".to_owned()),
            key_file: None,
            kind: Kind::Ftp {
                encrypted: false,
                opportunistic: false,
            },
            had_password: true,
        }];
        let plan = plan(Source::FileZilla, sites, Existing::default());
        let rows = plan.to_bookmarks();
        assert_eq!(rows[0].name, "Files");
        // The sidebar's folders are flat and FileZilla's nest, so the whole
        // prefix becomes one folder name rather than a row landing in the wrong
        // one.
        assert_eq!(rows[0].group, Some("Clients/Acme"));
        // A port that is not the default survives, because it is part of which
        // server this is.
        assert_eq!(rows[0].address, "ftp://acme@files.acme.example:2100");
        assert!(
            plan.add[0].notes.contains(&Note::PasswordNotImported),
            "the password promise is not weaker on the FTP side"
        );
    }

    #[test]
    fn two_sites_with_the_same_leaf_name_do_not_collide() {
        let plan = plan(
            Source::FileZilla,
            from_filezilla(SITEMANAGER).expect("parse"),
            Existing::default(),
        );
        let aliases: Vec<&str> = plan.to_config().map(|p| p.alias.as_str()).collect();
        assert_eq!(aliases, vec!["my-site", "work-prod", "work-staging-prod"]);
    }

    #[test]
    fn a_name_already_in_the_config_is_left_alone() {
        let plan = plan(
            Source::FileZilla,
            from_filezilla(SITEMANAGER).expect("parse"),
            // Matched case-insensitively: ssh_config host patterns are matched
            // case-insensitively too, so `Work-Prod` and `work-prod` are one host.
            Existing {
                aliases: &["Work-Prod".to_owned()],
                bookmarked: &[],
            },
        );
        assert!(plan.add.iter().all(|p| p.alias != "work-prod"));
        assert!(
            plan.skipped
                .iter()
                .any(|s| s.why == Why::AlreadyInConfig("work-prod".to_owned())),
            "and it says so rather than silently doing nothing: {:?}",
            plan.skipped
        );
    }

    #[test]
    fn a_site_with_nowhere_to_connect_is_skipped() {
        let sites = vec![Site {
            name: "Empty".to_owned(),
            host: String::new(),
            port: None,
            user: None,
            key_file: None,
            kind: Kind::Sftp,
            had_password: false,
        }];
        let plan = plan(Source::FileZilla, sites, Existing::default());
        assert!(plan.add.is_empty());
        assert_eq!(plan.skipped[0].why, Why::NoHostName);
    }

    #[test]
    fn a_name_that_would_break_the_config_is_made_safe() {
        // A space would make "My Site" two host patterns; a `*` would make the
        // host a wildcard matching servers nobody meant.
        assert_eq!(slug("My Site"), "my-site");
        assert_eq!(slug("prod*"), "prod");
        assert_eq!(slug("Work/Staging/prod"), "work-staging-prod");
        assert_eq!(slug("web.example.com"), "web.example.com");
        assert_eq!(slug("a  b"), "a-b", "runs of junk collapse to one hyphen");
        assert_eq!(
            slug("!!!"),
            "site",
            "a name of pure punctuation is still a site"
        );
    }

    #[test]
    fn the_rendered_block_is_ssh_config_a_person_would_write() {
        let plan = plan(
            Source::FileZilla,
            from_filezilla(SITEMANAGER).expect("parse"),
            Existing::default(),
        );
        let out = render(&plan, "2026-09-02");
        assert!(
            out.starts_with('\n'),
            "must not weld onto the previous line"
        );
        assert!(out.ends_with('\n'));
        assert!(out.contains("Host my-site\n    HostName sftp.example.com\n    Port 2222\n"));
        // Port 22 is the default, so an imported block does not restate it.
        assert!(out.contains("Host work-prod\n    HostName prod.example.com\n    User root\n"));
        assert!(!out.contains("Port 22\n"));
        assert!(out.contains("IdentityFile /home/u/.ssh/id_ed25519"));
    }

    #[test]
    fn nothing_to_import_renders_nothing_at_all() {
        // Not a header with no hosts under it: appending a comment block that
        // says an import happened, when none did, is a lie in someone's config.
        let plan = plan(Source::FileZilla, Vec::new(), Existing::default());
        assert_eq!(render(&plan, "2026-09-02"), "");
        assert_eq!(plan.summary(), "No FileZilla sites found.");
    }

    #[test]
    fn a_file_that_is_not_filezilla_xml_is_an_error_not_an_empty_import() {
        // "Found no sites" and "could not read the file" are different answers,
        // and reporting the second as the first is how a user concludes their
        // sites are gone.
        assert!(from_filezilla("<<not xml").is_err());
        assert_eq!(
            from_filezilla("<other><Thing/></other>").expect("valid xml"),
            Vec::new(),
            "valid XML that is not a sitemanager has no sites, and that is not an error"
        );
    }

    #[test]
    fn an_alias_cannot_resolve_to_two_hosts_in_a_combined_import() {
        let filezilla = from_filezilla(SITEMANAGER).unwrap();
        let putty = from_putty_session("My Site", "HostName=other.example.org\nProtocol=ssh\n");
        let plans = plan_sources(
            vec![(Source::FileZilla, filezilla), (Source::PuTTY, vec![putty])],
            Existing::default(),
        );
        let first = plans[0]
            .to_config()
            .find(|host| host.alias == "my-site")
            .unwrap();
        assert!(first.endpoint().contains("deploy@"));
        assert!(first.endpoint().ends_with("port 2222"));
        assert!(plans[1].add.is_empty());
        assert_eq!(
            plans[1].skipped[0].why,
            Why::AlreadyInConfig("my-site".into())
        );
        assert!(!explanation(&plans).contains('`'));
    }

    #[test]
    fn reviewed_names_are_rechecked_before_appending_any_hosts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".ssh/config");
        let site = |name| from_putty_session(name, "HostName=files.example.org\nProtocol=ssh\n");
        let plans = plan_sources(
            vec![(Source::PuTTY, vec![site("Studio"), site("Archive")])],
            Existing::default(),
        );
        let late = "Host ARCHIVE\n    HostName another.example.org\n";
        append_to_config(&path, late).unwrap();
        assert_eq!(
            append_reviewed(&path, &plans, "2026-12-22")
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), late);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        assert_eq!(
            path.parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }

    #[test]
    fn appending_leaves_what_was_already_there_exactly_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        // Deliberately no trailing newline: the common case for a hand-edited
        // file, and the one where a careless append welds `Host foo` onto the
        // end of someone's last line and breaks their config.
        std::fs::write(&config, "Host mine\n    HostName mine.example.com").unwrap();
        let before = std::fs::read_to_string(&config).unwrap();

        let plan = plan(
            Source::FileZilla,
            from_filezilla(SITEMANAGER).expect("parse"),
            Existing::default(),
        );
        append_to_config(&config, &render(&plan, "2026-09-02")).expect("append");

        let after = std::fs::read_to_string(&config).unwrap();
        assert!(
            after.starts_with(&before),
            "every byte that was there must still be there, unchanged and first"
        );
        assert!(after.contains("\nHost my-site\n"));
        assert!(
            !after.contains("mine.example.comHost") && !after.contains("mine.example.com\nHost"),
            "the new block must not run into the old last line: {after}"
        );
    }

    #[test]
    fn importing_into_a_machine_with_no_ssh_config_writes_one() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".ssh/config");
        let plan = plan(
            Source::FileZilla,
            from_filezilla(SITEMANAGER).expect("parse"),
            Existing::default(),
        );
        append_to_config(&config, &render(&plan, "2026-09-02")).expect("create and write");
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("Host my-site"));
    }

    #[test]
    fn an_import_with_nothing_to_add_does_not_touch_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::write(&config, "Host mine\n").unwrap();
        let plan = plan(Source::PuTTY, Vec::new(), Existing::default());
        append_to_config(&config, &render(&plan, "2026-09-02")).expect("no-op");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "Host mine\n");
    }

    #[test]
    fn a_putty_session_becomes_a_host() {
        let site = from_putty_session(
            "web server",
            "HostName=web.example.com\nPortNumber=2200\nUserName=deploy\nProtocol=ssh\n",
        );
        assert_eq!(site.host, "web.example.com");
        assert_eq!(site.port, Some(2200));
        assert_eq!(site.user.as_deref(), Some("deploy"));
        assert!(!site.had_password, "PuTTY session files hold no password");
        assert_eq!(site.kind, Kind::Sftp);
    }

    #[test]
    fn a_putty_session_that_is_not_ssh_is_skipped() {
        let site = from_putty_session("serial", "HostName=/dev/ttyS0\nProtocol=serial\n");
        assert_eq!(site.kind, Kind::Other("serial".to_owned()));
        let plan = plan(Source::PuTTY, vec![site], Existing::default());
        assert!(plan.add.is_empty());
        assert_eq!(plan.skipped[0].why, Why::NotSpoken("serial".to_owned()));
    }

    #[test]
    fn a_putty_session_name_is_decoded_from_its_filename() {
        assert_eq!(putty_session_name("web%20server"), "web server");
        assert_eq!(putty_session_name("plain"), "plain");
        // A stray percent is left alone rather than eating the next characters.
        assert_eq!(putty_session_name("100%"), "100%");
    }

    #[test]
    fn a_putty_key_is_kept_as_a_comment_because_ssh_cannot_read_it() {
        let site = from_putty_session(
            "boxes",
            "HostName=box.example.com\nProtocol=ssh\nPublicKeyFile=/home/u/keys/box.ppk\n",
        );
        let plan = plan(Source::PuTTY, vec![site], Existing::default());
        assert!(matches!(plan.add[0].notes[0], Note::PpkKey(_)));
        let out = render(&plan, "2026-09-02");
        assert!(
            out.contains("# IdentityFile /home/u/keys/box.ppk"),
            "commented, not dropped — a host that silently lost its key is a \
             host the user cannot debug: {out}"
        );
        assert!(
            !out.contains("\n    IdentityFile"),
            "and never live, because ssh cannot read a .ppk and would fail \
             instead of falling back to the agent: {out}"
        );
        assert!(plan.add[0].notes[0].to_string().contains("puttygen"));
    }

    #[test]
    fn the_headline_names_every_place_the_import_will_touch() {
        let ftp = |name: &str| Site {
            name: name.to_owned(),
            host: "files.example.com".to_owned(),
            port: None,
            user: Some(name.to_owned()),
            key_file: None,
            kind: Kind::Ftp {
                encrypted: true,
                opportunistic: false,
            },
            had_password: false,
        };
        let sftp = |name: &str| Site {
            kind: Kind::Sftp,
            ..ftp(name)
        };

        let only_hosts = plan(Source::PuTTY, vec![sftp("a")], Existing::default());
        assert_eq!(headline(&[only_hosts]), "Add 1 site to your SSH config");

        let only_rows = plan(
            Source::FileZilla,
            vec![ftp("a"), ftp("b")],
            Existing::default(),
        );
        assert_eq!(
            headline(&[only_rows]),
            "Add 2 FTP bookmarks to your sidebar"
        );

        // The case the old headline got wrong: it named one file for sites that
        // were going to two places.
        let both = plan(
            Source::FileZilla,
            vec![sftp("a"), ftp("b")],
            Existing::default(),
        );
        assert_eq!(headline(&[both]), "Add 1 SSH host and 1 FTP bookmark");

        let nothing = plan(Source::PuTTY, Vec::new(), Existing::default());
        assert_eq!(
            headline(std::slice::from_ref(&nothing)),
            "Nothing to import"
        );
        assert_eq!(
            explanation(&[nothing]),
            "",
            "no destinations means no promises about them"
        );
    }

    #[test]
    fn the_summary_leads_with_what_will_happen_and_names_the_password_case() {
        let plan = plan(
            Source::FileZilla,
            from_filezilla(SITEMANAGER).expect("parse"),
            Existing::default(),
        );
        assert_eq!(
            plan.summary(),
            // The count alone stopped being enough once an import had two
            // destinations: appending to a file other tools read and adding a
            // row only this app sees are not the same act, and a user agreeing
            // to "5 sites" is entitled to know which is which first.
            "5 sites, 2 as FTP bookmarks, 2 skipped, 1 saved password not imported from FileZilla"
        );
    }
}
