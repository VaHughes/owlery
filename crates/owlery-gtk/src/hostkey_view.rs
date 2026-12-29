// SPDX-License-Identifier: GPL-3.0-or-later

//! Turning a [`Trust`] verdict into the screen that expresses it — as data, not
//! as widgets.
//!
//! Split out from `window` for the same reason `owlery-theme` splits `css` from
//! `provider`: this half decides *what the user is told and what they may do
//! about it*, which is the half worth testing, and it runs under `cargo test`
//! with no display. The widget code is then a dumb renderer with no policy in
//! it — if a decision is being made in `window.rs`, it is in the wrong file.
//!
//! Two properties here are safety properties rather than presentation, and both
//! are enforced by construction:
//!
//! 1. **A revoked key has no accept action.** Not "the button is hidden" — the
//!    [`View`] for [`Trust::Revoked`] contains no [`Action::Accept`] at all, so
//!    there is no path through the renderer that produces one. `hostkey::trust`
//!    refuses a revoked key too; this is the same refusal stated where the user
//!    can see it, so they are never offered a door that is nailed shut.
//! 2. **A changed key cannot be accepted by reflex.** The design promises a typed
//!    confirmation and it is load-bearing: the whole failure mode of host-key
//!    alarms is that they become a dialog people dismiss. Retyping six
//!    characters of the *new* fingerprint is not security theatre — it is the
//!    cheapest available way to make the user look at the thing they are
//!    agreeing to.
//!
//! What this screen deliberately does **not** say: the first design had
//! "Trusted since 11 March 2024 · matched on 847 connections" and a
//! `known_hosts:14` line number. Owlery records none of that — `known_hosts` is
//! OpenSSH's file and it stores no history, and `HostKey` carries no line
//! number. Rendering plausible provenance we did not measure would be a lie
//! told by an app whose entire pitch is not lying about trust, so those rows are
//! absent until something real backs them.

use std::path::Path;

use owlery_transport::hostkey::{OfferedKey, Trust};
use owlery_transport::known_hosts::HostKey;
use owlery_transport::PlaintextWarning;

/// How loudly the screen speaks. Maps to a CSS class, never to a colour: the
/// values live in `owlery-theme`, and `danger`/`ok` are `Semantic`, which no
/// theme backend can repaint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Nothing is wrong. The key is the one we already trusted.
    Calm,
    /// A decision is needed, but nothing suggests an attack: a first connection,
    /// or a server that grew a new key type.
    Caution,
    /// The full alarm. A key we trusted has been replaced, or is revoked.
    Alarm,
}

impl Tone {
    /// The style class the window puts on the root widget. One class, so the
    /// stylesheet says how each tone looks in one place.
    #[must_use]
    pub const fn css_class(self) -> &'static str {
        match self {
            Tone::Calm => "tone-calm",
            Tone::Caution => "tone-caution",
            Tone::Alarm => "tone-alarm",
        }
    }

    /// The symbolic icon beside the headline. A name from the icon theme rather
    /// than a bundled asset: symbolic icons recolour to the label's colour, so
    /// the alarm triangle inherits `@danger` from the same token everything else
    /// on the band uses, instead of being a second place red is defined.
    #[must_use]
    pub const fn icon_name(self) -> &'static str {
        match self {
            Tone::Calm => "security-high-symbolic",
            Tone::Caution => "dialog-question-symbolic",
            Tone::Alarm => "dialog-warning-symbolic",
        }
    }
}

/// One fingerprint row. `emphasis` is what the row *means*, so the renderer does
/// not have to infer it from position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRow {
    pub caption: String,
    pub keytype: String,
    pub fingerprint: String,
    pub emphasis: Emphasis,
}

/// Whether a fingerprint row is the reassuring one or the frightening one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emphasis {
    /// A key the user's own `known_hosts` already vouches for.
    Established,
    /// The key the server presented on this connection.
    Offered,
}

/// A typed confirmation gate on an accept action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirm {
    /// Exactly what the user has to type, taken from the fingerprint they are
    /// being shown so the two cannot drift apart.
    pub expected: String,
    pub prompt: String,
}

impl Confirm {
    /// The last six characters of `fingerprint`, or `None` when there are not
    /// six to take.
    ///
    /// `None` is not a cosmetic outcome. `hostkey::verify` fills the fingerprint
    /// in with `unwrap_or_default()`, so a key whose base64 will not decode
    /// arrives here as an empty string — and a confirmation gate we cannot pose
    /// must fail closed, removing the accept action rather than waving it
    /// through ungated. See [`View::of`].
    #[must_use]
    pub fn last_six(fingerprint: &str) -> Option<Self> {
        let chars: Vec<char> = fingerprint.chars().collect();
        if chars.len() < 6 {
            return None;
        }
        let expected: String = chars[chars.len() - 6..].iter().collect();
        Some(Confirm {
            prompt: format!(
                "Type the last six characters of the new fingerprint ({expected}) to confirm \
                 you have compared it against a source you trust."
            ),
            expected,
        })
    }

    /// Whether what the user typed opens the gate. Case-sensitive on purpose:
    /// the fingerprint is base64, where case carries meaning, and a lenient
    /// comparison would quietly accept a mistyped confirmation.
    #[must_use]
    pub fn is_satisfied_by(&self, typed: &str) -> bool {
        typed.trim() == self.expected
    }
}

/// Something the user may do. The set is the whole permission model of this
/// screen: an action absent from the list is an action the window cannot offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Record the offered key in the user's `known_hosts` and continue.
    Accept {
        label: String,
        /// First contact offers to connect directly. A changed key or
        /// additional key type still gets a receipt before proceeding.
        connect_after_save: bool,
        /// `Some` when the user must retype part of the fingerprint first.
        confirm: Option<Confirm>,
        /// The key this would record.
        ///
        /// Carried on the action rather than looked up again from the verdict.
        /// The renderer used to `match` on `Trust` to find it, which meant the
        /// question "which verdicts have a key you may accept" was answered in
        /// two places — here, and in widget code that also needed a defensive
        /// branch for the case where the two disagreed. An action that cannot
        /// exist without its key removes both.
        offered: OfferedKey,
    },
    /// Continue without changing anything — only ever offered when the key is
    /// already trusted, so there is nothing to record.
    Proceed { label: String, primary: bool },
    /// Stop. Always present: a user who does not understand the screen must be
    /// able to leave it without making a decision.
    Cancel { label: String, primary: bool },
}

impl Action {
    /// Whether the window should give this action the default styling — the one
    /// the eye lands on and the keyboard reaches first.
    ///
    /// Exactly one action per screen is primary, and which one is a safety
    /// question, not a visual one: see [`View::of`].
    #[must_use]
    pub const fn is_primary(&self) -> bool {
        match self {
            // Never. Accepting a key is the consequential act on this screen and
            // must not be the thing a user does by reflex.
            Action::Accept { .. } => false,
            Action::Proceed { primary, .. } | Action::Cancel { primary, .. } => *primary,
        }
    }
}

/// The whole screen, as data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub tone: Tone,
    pub headline: String,
    pub explanation: String,
    pub keys: Vec<KeyRow>,
    /// Label/value rows of things we actually know. May be empty.
    pub facts: Vec<(String, String)>,
    /// The "nothing has been sent yet" promise, shown only where it is true.
    pub assurance: Option<String>,
    pub actions: Vec<Action>,
}

impl View {
    /// Build the screen for `host`'s verdict.
    ///
    /// `known_hosts` is the file `ssh` would consult for this target — passed in
    /// rather than looked up here because `hostkey::known_hosts_path` honours
    /// `UserKnownHostsFile` and needs to run `ssh`, which this pure function
    /// must not do.
    #[must_use]
    pub fn of(host: &str, trust: &Trust, known_hosts: Option<&Path>) -> View {
        // The probe sends a "none" authentication request. The SSH server
        // sees a username, even though no password or user key is offered.
        let assurance = Some(
            "The server may have seen your username. Owlery has not offered it a password or login key."
                .to_owned(),
        );
        let cancel_label = "Cancel connection";
        // On every screen that asks a question, walking away is the default.
        let cancel = Action::Cancel {
            label: cancel_label.to_owned(),
            primary: true,
        };

        match trust {
            Trust::Trusted => View {
                tone: Tone::Calm,
                headline: format!("{host} is the server you have trusted before"),
                explanation: "The key this server presented matches the one recorded in your \
                              known_hosts file."
                    .to_owned(),
                keys: Vec::new(),
                facts: facts(known_hosts, None),
                assurance: None,
                // The only screen where leaving is *not* the safe default:
                // the key is the one on file, so connecting is what the user
                // came to do and backing out is the unusual choice. Everywhere
                // else the emphasis goes the other way.
                actions: vec![
                    Action::Proceed {
                        label: "Connect".to_owned(),
                        primary: true,
                    },
                    Action::Cancel {
                        label: cancel_label.to_owned(),
                        primary: false,
                    },
                ],
            },

            Trust::Unknown {
                offered,
                fingerprint,
            } => View {
                tone: Tone::Caution,
                headline: format!("You have not connected to {host} before"),
                explanation:
                    "Compare the fingerprint with one you got directly from the server owner. \
                              If it matches, trust the key to add it to known_hosts and connect."
                        .to_owned(),
                keys: vec![offered_row(offered, fingerprint)],
                facts: facts(known_hosts, Some(&offered.keytype)),
                assurance,
                // No typed confirmation: there is no established key to weigh
                // this against, so retyping would add friction without adding
                // information. The user's real check is against an out-of-band
                // source, which we ask for in the explanation instead.
                actions: vec![
                    Action::Accept {
                        label: "Trust this key and connect".to_owned(),
                        connect_after_save: true,
                        confirm: None,
                        offered: offered.clone(),
                    },
                    cancel,
                ],
            },

            Trust::NewKeyType {
                offered,
                fingerprint,
                known,
            } => View {
                // Caution, not Alarm, and this is the whole point of the verdict
                // existing separately: servers legitimately add key types, and
                // an app that fires its loudest alarm at routine rotation
                // teaches its users to click through the loud alarm.
                tone: Tone::Caution,
                headline: format!("{host} offered a new type of key"),
                explanation: format!(
                    "You already trust {this_host} under {}, and it has now presented a {} key. \
                     Servers add key types routinely, so this is usually expected — but it is \
                     still a key you have not seen.",
                    describe_types(known),
                    offered.keytype,
                    this_host = host,
                ),
                keys: established_rows(known)
                    .chain(std::iter::once(offered_row(offered, fingerprint)))
                    .collect(),
                facts: facts(known_hosts, Some(&offered.keytype)),
                assurance,
                actions: vec![
                    Action::Accept {
                        label: "Trust this key too".to_owned(),
                        connect_after_save: false,
                        confirm: None,
                        offered: offered.clone(),
                    },
                    cancel,
                ],
            },

            Trust::Changed {
                offered,
                fingerprint,
                known,
            } => {
                let mut actions = Vec::new();
                // Fails closed: no confirmation gate, no accept action. See
                // `Confirm::last_six`.
                if let Some(confirm) = Confirm::last_six(fingerprint) {
                    actions.push(Action::Accept {
                        label: "Accept new key".to_owned(),
                        connect_after_save: false,
                        confirm: Some(confirm),
                        offered: offered.clone(),
                    });
                }
                actions.push(cancel);

                View {
                    tone: Tone::Alarm,
                    headline: format!("The host key for {host} has changed"),
                    explanation: "This usually means the server was rebuilt or its key was \
                                  rotated. It can also mean something is intercepting this \
                                  connection."
                        .to_owned(),
                    keys: established_rows(known)
                        .chain(std::iter::once(offered_row(offered, fingerprint)))
                        .collect(),
                    facts: facts(known_hosts, Some(&offered.keytype)),
                    assurance,
                    actions,
                }
            }

            Trust::Revoked {
                offered,
                fingerprint,
            } => View {
                tone: Tone::Alarm,
                headline: format!("The key {host} presented has been revoked"),
                explanation: "Your known_hosts file marks this exact key as revoked. Owlery will \
                              not connect to it and offers no way to override that here — if the \
                              revocation is stale, remove the @revoked line yourself, \
                              deliberately."
                    .to_owned(),
                keys: vec![offered_row(offered, fingerprint)],
                facts: facts(known_hosts, Some(&offered.keytype)),
                assurance,
                // Deliberately only Cancel. See the module docs.
                actions: vec![cancel],
            },
        }
    }

    /// The screen shown after the user accepted a key and it was written.
    ///
    /// A separate state rather than re-rendering as [`Trust::Trusted`]: both are
    /// calm and both are true, but only this one tells the user that *their
    /// decision changed a file on disk*. Silently showing the reassuring screen
    /// would hide the edit, and `known_hosts` is the user's file — the app
    /// should say when it has written to it.
    /// The gate for an FTPS server. There is no host key: the certificate is
    /// checked by the system's TLS library against the distribution's trust
    /// store, so there is nothing to compare and nothing to decide — the card
    /// says so and offers Connect, the way a trusted SSH key does.
    #[must_use]
    pub fn for_ftps(host: &str) -> View {
        View {
            tone: Tone::Calm,
            headline: format!("{host} will be reached over FTPS"),
            explanation: "The connection is encrypted with TLS before your user name or \
                          password is sent. The server's certificate is checked against \
                          this computer's trust store, the same one your browser uses."
                .to_owned(),
            keys: Vec::new(),
            facts: vec![(
                "Encryption".to_owned(),
                "TLS, before the login (FTPS, RFC 4217)".to_owned(),
            )],
            assurance: None,
            actions: vec![
                Action::Proceed {
                    label: "Connect".to_owned(),
                    primary: true,
                },
                Action::Cancel {
                    label: "Cancel connection".to_owned(),
                    primary: false,
                },
            ],
        }
    }

    /// HTTP-backed stores use the system TLS trust store; they have no SSH key.
    pub fn for_http_store(host: &str, protocol: &str, encrypted: bool) -> View {
        if !encrypted {
            let mut view = Self::for_plaintext_ftp(&PlaintextWarning::for_host(host));
            view.headline = format!("{protocol} to {host} is not encrypted");
            view.explanation = "Your credentials and files will cross the network without encryption. Continue only if you intend to use this unencrypted connection.".into();
            return view;
        }
        let mut view = Self::for_ftps(host);
        view.headline = format!("{host} will be reached over {protocol}");
        view.facts = vec![(
            "Encryption".into(),
            "HTTPS with the system certificate trust store".into(),
        )];
        view
    }

    /// The gate for plain FTP: an alarm, because the password is about to
    /// cross the network in the clear.
    ///
    /// The wording is the transport's (`PlaintextWarning`, tested there); this
    /// decides its shape. Two properties held by tests below: the primary
    /// action is always Cancel, and there is no `Accept` — there is no key to
    /// accept, and a typed confirmation would dress up a bad idea as a
    /// considered one. No assurance line either: "no credentials have been
    /// sent" is about to stop being true, and that is the point of the card.
    #[must_use]
    pub fn for_plaintext_ftp(warning: &PlaintextWarning) -> View {
        View {
            tone: Tone::Alarm,
            headline: warning.headline(),
            explanation: warning.detail(),
            keys: Vec::new(),
            facts: vec![("Encryption".to_owned(), "none".to_owned())],
            assurance: None,
            actions: vec![
                Action::Proceed {
                    label: warning.proceed_label().to_owned(),
                    primary: false,
                },
                Action::Cancel {
                    label: warning.cancel_label().to_owned(),
                    primary: true,
                },
            ],
        }
    }

    #[must_use]
    pub fn recorded(host: &str, known_hosts: Option<&Path>) -> View {
        View {
            tone: Tone::Calm,
            headline: format!("Owlery recorded the new key for {host}"),
            // No markup: a GtkLabel renders backticks and asterisks literally
            // unless it is told to parse Pango markup, and this text is not
            // worth turning markup parsing on for.
            explanation: "The key was appended to your known_hosts file. Nothing else in the \
                          file was changed, reordered or removed, so ssh and every other tool \
                          that reads it will see the same thing you do."
                .to_owned(),
            keys: Vec::new(),
            facts: facts(known_hosts, None),
            assurance: None,
            actions: vec![Action::Proceed {
                label: "Continue".to_owned(),
                primary: true,
            }],
        }
    }

    /// The accept action, if this screen has one. Convenience for the renderer,
    /// which must not go looking for one by index.
    #[must_use]
    pub fn accept(&self) -> Option<&Action> {
        self.actions
            .iter()
            .find(|a| matches!(a, Action::Accept { .. }))
    }
}

/// Every attempt probes the server. A retry or restored session already
/// has an explicit destination, so only a trusted result can continue.
#[derive(Debug, Clone, Copy)]
pub enum ConnectionIntent {
    New,
    Restore,
    Retry,
}

impl ConnectionIntent {
    #[must_use]
    pub const fn continue_without_prompt(self, trust: &Trust) -> bool {
        matches!(self, Self::Restore | Self::Retry) && matches!(trust, Trust::Trusted)
    }
}

/// A one-word name for a verdict, for logs.
///
/// Here rather than in the renderer: it is a fact about the verdict, and
/// `lib.rs` says a `match` on one has escaped if it appears in widget code.
/// Deliberately just the name — a log line is the wrong place for a
/// fingerprint, and "which screen did the user see" is all a log needs.
#[must_use]
pub const fn verdict_name(trust: &Trust) -> &'static str {
    match trust {
        Trust::Trusted => "trusted",
        Trust::Unknown { .. } => "unknown",
        Trust::NewKeyType { .. } => "new-key-type",
        Trust::Changed { .. } => "changed",
        Trust::Revoked { .. } => "revoked",
    }
}

fn offered_row(offered: &OfferedKey, fingerprint: &str) -> KeyRow {
    KeyRow {
        caption: "Offered now".to_owned(),
        keytype: offered.keytype.clone(),
        fingerprint: fingerprint.to_owned(),
        emphasis: Emphasis::Offered,
    }
}

fn established_rows(known: &[HostKey]) -> impl Iterator<Item = KeyRow> + '_ {
    known.iter().map(|k| KeyRow {
        caption: "Previously trusted".to_owned(),
        keytype: k.keytype.clone(),
        fingerprint: k.fingerprint(),
        emphasis: Emphasis::Established,
    })
}

/// A human list of the key types already on file: "ssh-ed25519", or
/// "ssh-rsa and ssh-ed25519".
fn describe_types(known: &[HostKey]) -> String {
    let mut types: Vec<&str> = known.iter().map(|k| k.keytype.as_str()).collect();
    // Sorted before deduping: `dedup` only collapses *adjacent* equals, so a
    // host recorded rsa, ed25519, rsa listed rsa twice.
    types.sort_unstable();
    types.dedup();
    match types.as_slice() {
        [] => "another key".to_owned(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Which step failed determines what the user can reasonably try next.
#[derive(Clone, Copy)]
pub enum Failure<'a> {
    Address,
    HostKey(&'a str),
    Connect(&'a str),
    Folder(&'a str),
}

#[must_use]
pub fn failure_words(failure: Failure<'_>) -> (String, String) {
    use crate::connect_view::shown_host;
    match failure {
        Failure::Address => (
            "Check the server address".into(),
            "Use an SSH alias, user@host or a supported server URL. Enter passwords only when asked.".into(),
        ),
        Failure::HostKey(host) => (
            format!("Could not check the host key for {}", shown_host(host)),
            "Check the server address and network connection, then try again. No key was saved.".into(),
        ),
        Failure::Connect(host) => (
            format!("Could not connect to {}", shown_host(host)),
            "Check the server address and your sign-in details, then try again. No files were transferred.".into(),
        ),
        Failure::Folder(host) => (
            format!("Could not open the starting folder on {}", shown_host(host)),
            "Sign-in worked. Check the folder name and permissions or start in the server’s home folder.".into(),
        ),
    }
}

/// The line that stays on screen for the whole of a plaintext FTP session.
///
/// The gate is passed once; this is not. A session that looked like every
/// other once the card was gone would let the one fact the user was warned
/// about fade — and the next thing typed into it might be a production
/// password.
#[must_use]
pub fn plaintext_banner(host: &str) -> String {
    format!(
        "Not encrypted: everything sent to {host}, including your password, crosses the \
         network in the clear."
    )
}

/// Persistent disclosure for protocols whose connection used plaintext.
#[must_use]
pub fn session_warning(host: &str) -> Option<String> {
    use owlery_transport::{Destination, Target};
    match (Target {
        host: host.to_owned(),
        config_file: None,
    })
    .destination()
    .ok()?
    {
        Destination::Ftp(address) if !address.encrypted => Some(plaintext_banner(&address.host)),
        Destination::WebDav(address) if address.endpoint.starts_with("http://") => {
            Some(plaintext_banner(&address.endpoint))
        }
        Destination::S3(address) if address.endpoint.starts_with("http://") => Some(format!(
            "Not encrypted: files and request metadata sent to {} cross the network in the clear.",
            address.endpoint
        )),
        _ => None,
    }
}

fn facts(known_hosts: Option<&Path>, keytype: Option<&str>) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    if let Some(kt) = keytype {
        rows.push(("Key type".to_owned(), kt.to_owned()));
    }
    if let Some(path) = known_hosts {
        rows.push(("Checked against".to_owned(), path.display().to_string()));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_ftp_defaults_to_cancel_and_offers_nothing_to_accept() {
        let view = View::for_plaintext_ftp(&PlaintextWarning::for_host("files.example.com"));
        assert_eq!(view.tone, Tone::Alarm);
        assert!(view.assurance.is_none(), "nothing is safe to promise here");
        assert!(
            !view
                .actions
                .iter()
                .any(|a| matches!(a, Action::Accept { .. })),
            "there is no key to accept"
        );
        let primary: Vec<&Action> = view.actions.iter().filter(|a| a.is_primary()).collect();
        assert!(
            matches!(primary.as_slice(), [Action::Cancel { .. }]),
            "{primary:?}"
        );
        // The transport's wording: the headline states the fact, the detail
        // names the host — and the host must be in there, because a warning
        // that reads the same for every server is a warning read for none.
        assert!(
            view.explanation.contains("files.example.com"),
            "{}",
            view.explanation
        );
    }

    #[test]
    fn ftps_is_calm_and_names_what_checks_the_certificate() {
        let view = View::for_ftps("files.example.com");
        assert_eq!(view.tone, Tone::Calm);
        assert!(view.keys.is_empty());
        assert!(
            view.explanation.contains("trust store"),
            "{}",
            view.explanation
        );
        assert!(matches!(
            view.actions.as_slice(),
            [
                Action::Proceed { primary: true, .. },
                Action::Cancel { primary: false, .. }
            ]
        ));
    }

    #[test]
    fn a_failed_ftp_connection_is_not_described_as_a_host_key_problem() {
        let (headline, why) = failure_words(Failure::Connect("ftps://owlery@127.0.0.1:2122"));
        assert_eq!(headline, "Could not connect to owlery@127.0.0.1");
        assert!(!why.contains("host key"), "{why}");
        let (headline, why) = failure_words(Failure::HostKey("prod"));
        assert_eq!(headline, "Could not check the host key for prod");
        assert!(why.contains("key"), "{why}");
        let (headline, _) = failure_words(Failure::Connect("prod"));
        assert_eq!(headline, "Could not connect to prod");
        let (_, why) = failure_words(Failure::Folder("prod"));
        assert!(why.contains("Sign-in worked"));
    }

    #[test]
    fn the_plaintext_banner_names_the_host_and_the_password() {
        let line = plaintext_banner("files.example.com");
        assert!(
            line.contains("files.example.com") && line.contains("password"),
            "{line}"
        );
    }
    #[test]
    fn plaintext_http_sessions_keep_the_connection_warning() {
        assert!(session_warning("webdav://user@127.0.0.1/dav/")
            .unwrap()
            .contains("password"));
        assert!(session_warning("s3+http://KEY@127.0.0.1/bucket")
            .unwrap()
            .contains("files and request metadata"));
        for host in [
            "prod",
            "ftps://user@example.com",
            "webdavs://user@example.com/dav/",
            "s3://KEY@example.com/bucket",
        ] {
            assert!(session_warning(host).is_none(), "{host}");
        }
    }
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;
    use owlery_transport::hostkey::OfferedKey;
    use owlery_transport::known_hosts::{self, KnownHosts};

    const OLD: &str = "old";
    const NEW: &str = "new";

    /// A well-formed SSH key blob: length-prefixed strings, the first of which
    /// names the key's own type.
    ///
    /// Not arbitrary base64. `known_hosts` refuses a line whose blob disagrees
    /// with its type token — OpenSSH's own rule — so a lazier fixture is not
    /// merely unrealistic, it does not parse at all. `seed` is what makes two
    /// keys of the same type differ.
    fn key_b64(keytype: &str, seed: &str) -> String {
        fn push(out: &mut Vec<u8>, s: &str) {
            out.extend_from_slice(&u32::try_from(s.len()).expect("short").to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        let mut blob = Vec::new();
        push(&mut blob, keytype);
        push(&mut blob, seed);
        B64.encode(blob)
    }

    /// A real `HostKey`, built the only way the library allows: by parsing a
    /// known_hosts line. Going through the parser means these fixtures are
    /// exactly what the file format produces, fingerprints included.
    fn host_key(keytype: &str, seed: &str) -> HostKey {
        let line = format!("example.test {keytype} {}", key_b64(keytype, seed));
        KnownHosts::parse(&line)
            .lookup("example.test", 22)
            .trusted
            .into_iter()
            .next()
            .expect("fixture line should parse")
    }

    fn offered(keytype: &str, seed: &str) -> OfferedKey {
        OfferedKey {
            keytype: keytype.to_owned(),
            key_b64: key_b64(keytype, seed),
            host_entry: "example.test".to_owned(),
        }
    }

    fn fp(keytype: &str, seed: &str) -> String {
        known_hosts::fingerprint(&key_b64(keytype, seed)).expect("fixture key should be base64")
    }

    fn changed() -> Trust {
        Trust::Changed {
            offered: offered("ssh-ed25519", NEW),
            fingerprint: fp("ssh-ed25519", NEW),
            known: vec![host_key("ssh-ed25519", OLD)],
        }
    }

    #[test]
    fn only_trusted_retries_and_restored_sessions_skip_the_verdict_card() {
        for trust in all_verdicts() {
            assert!(!ConnectionIntent::New.continue_without_prompt(&trust));
            for intent in [ConnectionIntent::Restore, ConnectionIntent::Retry] {
                assert_eq!(
                    intent.continue_without_prompt(&trust),
                    matches!(trust, Trust::Trusted)
                );
            }
        }
    }

    fn all_verdicts() -> Vec<Trust> {
        vec![
            Trust::Trusted,
            Trust::Unknown {
                offered: offered("ssh-ed25519", NEW),
                fingerprint: fp("ssh-ed25519", NEW),
            },
            Trust::NewKeyType {
                offered: offered("ssh-ed25519", NEW),
                fingerprint: fp("ssh-ed25519", NEW),
                known: vec![host_key("ssh-rsa", OLD)],
            },
            changed(),
            Trust::Revoked {
                offered: offered("ssh-ed25519", NEW),
                fingerprint: fp("ssh-ed25519", NEW),
            },
        ]
    }

    // ---- the two safety properties ------------------------------------------

    #[test]
    fn a_revoked_key_has_no_accept_action_at_all() {
        let v = View::of(
            "prod.example",
            &Trust::Revoked {
                offered: offered("ssh-ed25519", NEW),
                fingerprint: fp("ssh-ed25519", NEW),
            },
            None,
        );
        assert_eq!(v.accept(), None, "revoked must not be acceptable");
        assert_eq!(v.actions.len(), 1, "cancel and nothing else");
        assert!(matches!(v.actions[0], Action::Cancel { .. }));
    }

    #[test]
    fn a_changed_key_is_gated_on_retyping_the_new_fingerprint() {
        let trust = changed();
        let v = View::of("prod.example", &trust, None);
        let Some(Action::Accept {
            confirm: Some(confirm),
            ..
        }) = v.accept()
        else {
            panic!("a changed key should be acceptable, but only through a gate");
        };

        // The gate quotes the key being accepted, not the one being replaced —
        // confirming the old fingerprint would confirm nothing.
        let new = fp("ssh-ed25519", NEW);
        assert!(new.ends_with(&confirm.expected));
        assert_eq!(confirm.expected.chars().count(), 6);
        assert!(!fp("ssh-ed25519", OLD).ends_with(&confirm.expected));

        assert!(confirm.is_satisfied_by(&confirm.expected.clone()));
        assert!(confirm.is_satisfied_by(&format!("  {}  ", confirm.expected)));
        assert!(!confirm.is_satisfied_by(""));
        assert!(!confirm.is_satisfied_by(&new[..6]));
    }

    #[test]
    fn the_confirmation_is_case_sensitive() {
        // Fingerprints are base64, where case carries meaning. A lenient
        // comparison would accept a confirmation the user got wrong.
        let confirm = Confirm::last_six("SHA256:abcdefABCDEF").expect("long enough");
        assert_eq!(confirm.expected, "ABCDEF");
        assert!(!confirm.is_satisfied_by("abcdef"));
    }

    #[test]
    fn an_unreadable_fingerprint_fails_closed_rather_than_ungated() {
        // hostkey::verify fills the fingerprint with unwrap_or_default(), so a
        // key whose base64 will not decode arrives as "". We cannot pose the
        // gate, so we must not offer the action.
        assert_eq!(Confirm::last_six(""), None);
        assert_eq!(Confirm::last_six("SHA25"), None);

        let v = View::of(
            "prod.example",
            &Trust::Changed {
                offered: offered("ssh-ed25519", "unreadable"),
                fingerprint: String::new(),
                known: vec![host_key("ssh-ed25519", OLD)],
            },
            None,
        );
        assert_eq!(v.accept(), None);
        assert_eq!(v.tone, Tone::Alarm);
    }

    // ---- tone: the alarm must stay rare to stay loud -------------------------

    #[test]
    fn a_new_key_type_is_caution_not_the_full_alarm() {
        // Servers add key types routinely. Firing the loudest alarm here is how
        // users learn to click through the loudest alarm.
        let v = View::of(
            "prod.example",
            &Trust::NewKeyType {
                offered: offered("ssh-ed25519", NEW),
                fingerprint: fp("ssh-ed25519", NEW),
                known: vec![host_key("ssh-rsa", OLD)],
            },
            None,
        );
        assert_eq!(v.tone, Tone::Caution);
        assert_ne!(View::of("p", &changed(), None).tone, v.tone);

        // ...and it is still acceptable without a typed gate: nothing here
        // contradicts what the user already trusts.
        assert!(matches!(
            v.accept(),
            Some(Action::Accept { confirm: None, .. })
        ));
    }

    #[test]
    fn a_first_connection_is_caution_and_ungated() {
        let v = View::of(
            "prod.example",
            &Trust::Unknown {
                offered: offered("ssh-ed25519", NEW),
                fingerprint: fp("ssh-ed25519", NEW),
            },
            None,
        );
        assert_eq!(v.tone, Tone::Caution);
        // There is no established key to compare against, so a retype would add
        // friction without adding information.
        assert!(matches!(
            v.accept(),
            Some(Action::Accept { confirm: None, .. })
        ));
    }

    #[test]
    fn a_trusted_key_is_calm_and_records_nothing() {
        let v = View::of("prod.example", &Trust::Trusted, None);
        assert_eq!(v.tone, Tone::Calm);
        assert_eq!(v.accept(), None, "nothing to record — the key is on file");
        assert!(v
            .actions
            .iter()
            .any(|a| matches!(a, Action::Proceed { .. })));
        // No "nothing has been sent" reassurance: there is nothing to reassure
        // about, and a promise repeated everywhere stops being read anywhere.
        assert_eq!(v.assurance, None);
    }

    // ---- properties that hold across every verdict ---------------------------

    #[test]
    fn the_recorded_screen_says_a_file_was_written() {
        let v = View::recorded("prod.example", Some(Path::new("/home/u/.ssh/known_hosts")));
        assert_eq!(v.tone, Tone::Calm);
        assert!(v.explanation.contains("appended"));
        // The append-never-rewrite promise is an architecture invariant; if the
        // screen stops saying it, the user loses the only place it is visible.
        assert!(v.explanation.contains("reordered"));
        assert_eq!(
            v.accept(),
            None,
            "already recorded — nothing left to accept"
        );
    }

    #[test]
    fn only_first_contact_connects_immediately_after_explicit_trust() {
        for trust in all_verdicts() {
            let view = View::of("studio", &trust, None);
            assert_eq!(
                matches!(
                    view.accept(),
                    Some(Action::Accept {
                        connect_after_save: true,
                        ..
                    })
                ),
                matches!(trust, Trust::Unknown { .. })
            );
            if let Some(assurance) = view.assurance {
                assert!(assurance.contains("may have seen your username"));
            }
        }
    }

    #[test]
    fn exactly_one_action_is_the_default_and_it_is_never_accept() {
        for trust in all_verdicts() {
            let v = View::of("prod.example", &trust, None);
            let primary: Vec<&Action> = v.actions.iter().filter(|a| a.is_primary()).collect();
            assert_eq!(primary.len(), 1, "{trust:?}: {:?}", v.actions);
            assert!(
                !matches!(primary[0], Action::Accept { .. }),
                "{trust:?}: accepting a key must never be the default action"
            );
        }
    }

    #[test]
    fn the_default_action_is_leaving_unless_the_key_is_already_trusted() {
        // A screen that asks a question defaults to the answer that changes
        // nothing. The calm screen asks nothing, so its default is the thing the
        // user actually came to do.
        let calm = View::of("prod.example", &Trust::Trusted, None);
        assert!(matches!(
            calm.actions.iter().find(|a| a.is_primary()),
            Some(Action::Proceed { .. })
        ));

        for trust in all_verdicts().into_iter().filter(|t| *t != Trust::Trusted) {
            let v = View::of("prod.example", &trust, None);
            assert!(
                matches!(
                    v.actions.iter().find(|a| a.is_primary()),
                    Some(Action::Cancel { .. })
                ),
                "{trust:?} should default to cancelling"
            );
        }
    }

    #[test]
    fn every_verdict_can_be_walked_away_from() {
        for trust in all_verdicts() {
            let v = View::of("prod.example", &trust, None);
            assert!(
                v.actions.iter().any(|a| matches!(a, Action::Cancel { .. })),
                "{trust:?} left the user no way out"
            );
        }
    }

    #[test]
    fn every_verdict_that_asks_a_question_promises_nothing_was_sent() {
        for trust in all_verdicts() {
            let v = View::of("prod.example", &trust, None);
            if v.tone == Tone::Calm {
                continue;
            }
            assert!(
                v.assurance.is_some(),
                "{trust:?} asked the user to decide without the promise the design makes"
            );
        }
    }

    #[test]
    fn every_verdict_names_the_host_in_its_headline() {
        for trust in all_verdicts() {
            let v = View::of("prod.example", &trust, None);
            assert!(
                v.headline.contains("prod.example"),
                "{trust:?}: {}",
                v.headline
            );
        }
    }

    #[test]
    fn the_alarm_shows_the_old_and_new_fingerprints_in_that_order() {
        let v = View::of("prod.example", &changed(), None);
        assert_eq!(v.keys.len(), 2);
        assert_eq!(v.keys[0].emphasis, Emphasis::Established);
        assert_eq!(v.keys[0].fingerprint, fp("ssh-ed25519", OLD));
        assert_eq!(v.keys[1].emphasis, Emphasis::Offered);
        assert_eq!(v.keys[1].fingerprint, fp("ssh-ed25519", NEW));
        assert_ne!(v.keys[0].fingerprint, v.keys[1].fingerprint);
    }

    #[test]
    fn facts_report_only_what_was_measured() {
        // The design shows "Trusted since 11 March 2024 · matched on 847
        // connections" and a known_hosts line number. We record none of those.
        // This test exists to fail if someone reinstates them from the design
        // without first making them true.
        let v = View::of(
            "prod.example",
            &changed(),
            Some(Path::new("/home/u/.ssh/known_hosts")),
        );
        let labels: Vec<&str> = v.facts.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["Key type", "Checked against"]);
        assert_eq!(v.facts[1].1, "/home/u/.ssh/known_hosts");
        assert!(!v.facts[1].1.contains(':'), "no line number is known");
    }

    #[test]
    fn known_types_are_listed_readably() {
        assert_eq!(describe_types(&[]), "another key");
        assert_eq!(describe_types(&[host_key("ssh-rsa", OLD)]), "ssh-rsa");
        // Non-adjacent repeats collapse too: `dedup` alone only sees neighbours,
        // so this listed ssh-rsa twice.
        assert_eq!(
            describe_types(&[
                host_key("ssh-rsa", OLD),
                host_key("ssh-ed25519", NEW),
                host_key("ssh-rsa", NEW),
            ]),
            "ssh-ed25519 and ssh-rsa"
        );
        assert_eq!(
            describe_types(&[
                host_key("ecdsa-sha2-nistp256", NEW),
                host_key("ssh-rsa", OLD)
            ]),
            "ecdsa-sha2-nistp256 and ssh-rsa"
        );
    }

    #[test]
    fn each_tone_looks_different_from_the_others() {
        // A tone that shares a class or an icon with another tone is a tone the
        // user cannot tell apart, which defeats the point of having three.
        let tones = [Tone::Calm, Tone::Caution, Tone::Alarm];
        for (i, a) in tones.iter().enumerate() {
            for b in &tones[i + 1..] {
                assert_ne!(a.css_class(), b.css_class(), "{a:?} vs {b:?}");
                assert_ne!(a.icon_name(), b.icon_name(), "{a:?} vs {b:?}");
            }
        }
    }
}
