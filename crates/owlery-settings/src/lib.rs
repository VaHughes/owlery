// SPDX-License-Identifier: GPL-3.0-or-later

//! What the user has decided, and where it is kept.
//!
//! Three things were defaults with no visible control: whether a password may
//! be written to the keyring, how large a file Owlery will keep a copy of
//! before replacing it, and which theme to wear. The first two are promises
//! about the user's own machine, and a promise nobody can see or change is one
//! they have to take on trust — which is the opposite of what this program is
//! for.
//!
//! Shared by the window and the daemon, and read at the moment it matters
//! rather than at startup. That costs a small file read per overwrite and per
//! saved password, and buys a setting that takes effect when it is changed
//! instead of when the daemon is next restarted. For a user turning off "save
//! passwords" *because* they just thought better of it, the difference is the
//! whole point.

use std::collections::BTreeMap;
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

pub mod bandwidth;
pub use bandwidth::{Bandwidth, BandwidthSchedule};

/// Which palette to wear.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follow the desktop. The default, because a client that ignores the
    /// desktop's own choice is one more thing to configure.
    #[default]
    System,
    Light,
    Dark,
    /// Adopt the desktop's *own colours*, not merely its light/dark preference.
    ///
    /// A different thing from `System`, which keeps Owlery's hues and only
    /// follows the side. This reads the desktop theme's palette and uses its
    /// ground and accent — and, crucially, still not its `danger` and `ok`:
    /// those stay ours, because a desktop theme is free to define a red
    /// "success" colour and one installed here does. See
    /// `owlery_theme::desktop`.
    ///
    /// Last in the list because it is the specialised answer: it only means
    /// anything on a desktop that publishes a palette we can read.
    Desktop,
}

impl Theme {
    /// Every choice, in the order they should be offered.
    pub const ALL: [Theme; 4] = [Theme::System, Theme::Light, Theme::Dark, Theme::Desktop];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Theme::System => "Match the desktop",
            Theme::Light => "Light",
            Theme::Dark => "Dark",
            Theme::Desktop => "Use the desktop's colours",
        }
    }
}

/// How large a replaced file Owlery will keep a copy of, in megabytes.
///
/// The default is the limit the engine has always had. Zero means keep nothing,
/// which is a real answer for someone working on a small disk — and one the
/// journal already knows how to record, since a file over the limit is marked
/// not undoable rather than silently unkept.
pub const DEFAULT_KEEP_MB: u64 = 256;

/// What to do when a transfer would land on a file that is already there,
/// decided ahead of time for one direction.
///
/// Two of these, one per direction, because the two questions have different
/// stakes and people answer them differently: a download that clashes is
/// usually an old copy on *this* machine, which they are happy to replace,
/// while an upload that clashes is somebody's live file on the server. WinSCP
/// remembers an answer per direction and FileZilla has a default action for
/// each; a single remembered answer would be wrong for one of them.
///
/// `Ask` is the default and the only answer that costs nothing to be wrong
/// about. The others are opt-in, and a remembered `Replace` still goes through
/// the snapshot store — so the promise that nothing is lost holds even for a
/// user who has told the dialog to stop asking.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictDefault {
    #[default]
    Ask,
    Skip,
    Replace,
    KeepBoth,
}

impl ConflictDefault {
    /// Every answer, in the order a settings screen should offer them: the
    /// default first, then from least to most consequential.
    pub const ALL: [ConflictDefault; 4] = [
        ConflictDefault::Ask,
        ConflictDefault::Skip,
        ConflictDefault::Replace,
        ConflictDefault::KeepBoth,
    ];

    /// The word beside the radio button.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            ConflictDefault::Ask => "Ask every time",
            ConflictDefault::Skip => "Skip it",
            ConflictDefault::Replace => "Replace it",
            ConflictDefault::KeepBoth => "Keep both",
        }
    }
}

/// Where a password goes when the user ticks "remember".
///
/// The keyring is the default because it is the desktop's own store and Owlery
/// then holds no secret material at rest at all. The vault exists for people
/// without a working Secret Service — a bare window manager, a server desktop,
/// a broken gnome-keyring — who would otherwise have to type every password
/// every time. It is a file Owlery encrypts itself under a master password,
/// which is the one place the daemon owns cryptography (`vault.rs` says what
/// and why), so it is a choice and never a fallback taken silently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PasswordStore {
    #[default]
    Keyring,
    Vault,
}

impl PasswordStore {
    pub const ALL: [PasswordStore; 2] = [PasswordStore::Keyring, PasswordStore::Vault];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            PasswordStore::Keyring => "The system keyring",
            PasswordStore::Vault => "An Owlery vault, locked with a master password",
        }
    }
}

/// The most transfers the engine will run at once, whatever the file says.
///
/// Eight, not more: every concurrent transfer to one host is another `ssh`
/// session, and `MaxSessions` defaults to ten on OpenSSH — leaving room for the
/// window's own browsing session and a shell the user has open.
pub const MAX_TRANSFERS_AT_ONCE: u32 = 8;

/// Which shortcut the user has moved, and where they moved it to.
///
/// Text on both sides, and *only* text. This crate is linked by the daemon,
/// which must never learn about the toolkit — so it cannot hold a `gdk::Key`,
/// and inventing a second key type here that the window would have to translate
/// would be a wire format with two definitions, which is how a wire format
/// drifts. The window's `keymap` module owns what an entry *means*: which
/// actions exist, which keys are spelled how, and which of them nobody is
/// allowed to take. This half owns only the promise that a bad entry cannot
/// cost the user anything but that entry.
///
/// An empty map is the whole of the default keymap, so a user who has never
/// opened the shortcuts screen gets a settings file byte-identical to the one
/// the previous version wrote — the same rule the bookmarks file follows.
///
/// The value is the binding text (`"ctrl+shift+n"`). An **empty** value is not
/// a mistake: it is the user saying this action has no shortcut at all, which
/// is a different statement from not mentioning it, and the two have to be
/// tellable apart or "take this key off Delete" would be unsayable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Shortcuts(BTreeMap<String, String>);

impl Shortcuts {
    #[must_use]
    pub fn new() -> Shortcuts {
        Shortcuts::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// What the file says about one action, if anything. An empty string means
    /// "no shortcut" and is not the same as `None`.
    #[must_use]
    pub fn get(&self, action: &str) -> Option<&str> {
        self.0.get(action).map(String::as_str)
    }

    /// Every entry, in a stable order — `BTreeMap`, so the file a save writes
    /// does not shuffle its lines between runs and a diff of it is readable.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Move an action onto a binding, or — with an empty string — off every
    /// binding.
    pub fn set(&mut self, action: impl Into<String>, binding: impl Into<String>) {
        self.0.insert(action.into(), binding.into());
    }

    /// Forget an override, so the action goes back to whatever the default is.
    pub fn clear(&mut self, action: &str) {
        self.0.remove(action);
    }
}

impl FromIterator<(String, String)> for Shortcuts {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(iter: I) -> Shortcuts {
        Shortcuts(iter.into_iter().collect())
    }
}

impl<'de> Deserialize<'de> for Shortcuts {
    /// Read the map without letting one entry take the file down with it.
    ///
    /// A plain `BTreeMap<String, String>` makes `"delete": 5` — a typo, or a
    /// value a future version writes as an object — a parse error, and a parse
    /// error here is not a lost shortcut: [`Settings::load`] marks the *whole
    /// file* read-only, so the theme, the keyring choice and the snapshot
    /// ceiling would all revert and the settings screen would refuse to save.
    /// The same reasoning as the bookmarks file's `label_or_none`, and the same
    /// answer: an entry we cannot read is an entry that is not there.
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Shortcuts, D::Error> {
        let raw = BTreeMap::<String, serde_json::Value>::deserialize(d)?;
        Ok(Shortcuts(
            raw.into_iter()
                .filter_map(|(k, v)| match v {
                    serde_json::Value::String(s) => Some((k, s)),
                    _ => None,
                })
                .collect(),
        ))
    }
}

/// The user's preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: Theme,
    /// Whether a password may be written to the OS keyring at all.
    ///
    /// Off means Owlery never stores one — not that it stops asking. The
    /// session still gets its password; only the convenience of not typing it
    /// again is given up, which is the trade the person turning this off is
    /// making on purpose.
    pub save_passwords: bool,
    /// Ceiling on what is copied aside before an overwrite, in megabytes.
    pub keep_replaced_mb: u64,
    /// Show only the remote pane.
    ///
    /// WinSCP's "Explorer" interface, and the reason it exists:
    /// two panes is the right default for people who move
    /// files between two places, and one pane is less to explain to somebody
    /// who thinks of the server as the only place. The local pane is *hidden*,
    /// not discarded — it keeps its directory, so F5 still has an honest
    /// destination rather than an invented one.
    #[serde(default)]
    pub single_pane: bool,
    /// Whether the person has ever been asked which shape the window should be.
    ///
    /// The question of a dual-pane or single-pane default is
    /// settled by not having a default to be wrong about: the first connect
    /// sheet asks, and this records that it has. Set by *connecting*, not only
    /// by answering, so somebody with no opinion is asked once and never
    /// again. `connect_view::pane_question` is the decision and says why.
    ///
    /// False for every file written before this existed, which is right: those
    /// installs have never been asked either.
    #[serde(default)]
    pub pane_mode_chosen: bool,
    /// The strip of key hints along the bottom of the window.
    ///
    /// On by default: the window is keyboard-first and user research
    /// asks for the bar by name, so a keyboard-first window that hides what the
    /// keys are by default has the property without the affordance. Off is for people who have
    /// learned them and would rather have the thirty pixels.
    #[serde(default = "yes")]
    pub hints: bool,
    /// Tighter rows, for people who would rather see forty files than thirty.
    ///
    /// People who administer servers value predictability above gloss,
    /// and this is that trade made explicit rather than chosen for them.
    #[serde(default)]
    pub dense: bool,
    /// Whether the bookmark sidebar is folded away to its disclosure arrow.
    ///
    /// A window preference rather than workspace state, and the difference is
    /// the one `workspace.rs` draws: which tabs were open is a fact about last
    /// session, but "I do not use bookmarks" is a standing answer that should
    /// survive a machine move along with the rest of this file.
    ///
    /// Collapsed hides the list, never the bookmarks: the file is untouched,
    /// the sidebar keeps its arrow so the way back is visible, and the Tab
    /// cycle walks past it by the same rule that already walks past a hidden
    /// local pane — `focus_bookmarks` answers "nothing to land on".
    ///
    /// On by default to leave more room for the file panes. Opening it with
    /// the arrow or Ctrl+B is remembered, so an explicit choice wins.
    #[serde(default = "yes")]
    pub bookmarks_collapsed: bool,
    /// Draw a transfer's progress as an owl carrying the file, rather than a bar.
    ///
    /// On by default, which is a deliberate reversal of the usual rule in this
    /// file that the unusual thing is opt-in. The product is called Owlery
    /// because an owlery is where messenger owls are kept; a file crossing a
    /// gap is the thing it is named after, and a program whose one flourish is
    /// hidden behind a checkbox nobody finds has the personality without the
    /// personality.
    ///
    /// It is a switch rather than a fact of the window because
    /// people who administer servers value predictability above gloss,
    /// and forty rows of moving wings is a different proposition from one. Off
    /// gives the plain bar back, unchanged.
    ///
    /// It never invents motion: a paused or queued job's owl is still, and a
    /// job whose total is unknown gets no owl at all, for the same reason it
    /// gets no bar — see `queue_view::progress_of`.
    #[serde(default = "yes")]
    pub playful_progress: bool,
    /// How tall the transfer queue was left, in pixels. `0` means "never
    /// dragged", and the layout picks.
    ///
    /// The *queue's* height rather than the divider's position, because the
    /// divider's position is measured from the top and would mean something
    /// different every time the window changed size — drag the queue to six
    /// rows, maximise, and a stored position would hand those rows to the
    /// listings. The height of the thing the person was actually sizing is the
    /// number that survives a resize.
    #[serde(default)]
    pub queue_height: u32,
    /// Reopen last time's tabs at launch without asking.
    ///
    /// Off by default: every saved tab is a host-key check and possibly a
    /// credential prompt, and a program that connects to three servers the
    /// moment it starts is spending trust the user has not given it today.
    /// The connect sheet offers the tabs back either way; this only skips the
    /// offer.
    #[serde(default)]
    pub reopen_tabs: bool,
    /// Shortcuts the user has moved. Empty is the default keymap; see
    /// [`Shortcuts`] for why it is text and not keys.
    ///
    /// Not written when empty, so adding this field changes nobody's file until
    /// they change a shortcut.
    #[serde(default, skip_serializing_if = "Shortcuts::is_empty")]
    pub shortcuts: Shortcuts,
    /// Whether speed limits apply at all.
    ///
    /// The switch is separate from the numbers on purpose, and it is the half
    /// of this feature people actually reach for: a link is capped so the
    /// household can watch something, and then one upload needs to be quick.
    /// Turning the cap off by zeroing the fields means retyping them
    /// afterwards, so in practice it is never turned back on. Off by default,
    /// because a program that silently slows a transfer down is worse than one
    /// that does not have the feature.
    pub speed_limits_on: bool,
    /// The cap every host runs under unless it has one of its own, in
    /// kibibytes per second. Zero is no limit — the same unit and the same
    /// "zero means no ceiling" reading as `keep_replaced_mb`.
    pub speed_limit_kb: u64,
    /// Optional daily window, evaluated in this machine's local time.
    pub bandwidth_schedule: BandwidthSchedule,
    /// Caps for individual hosts, keyed by **ssh_config host alias**.
    ///
    /// The alias and not a hostname, because the alias is what Owlery has:
    /// invariant 12 says we enumerate names and `ssh` resolves them, so the
    /// daemon never learns the address a job is going to and could not key
    /// this on one without asking `ssh -G` at every chunk.
    ///
    /// A `BTreeMap` so the file is written in a stable order — this is a file
    /// people hand-edit and diff, and a set that reshuffled itself on every
    /// save would make every save look like a change.
    pub host_speed_limit_kb: BTreeMap<String, u64>,
    /// What an upload does when the file is already on the server.
    #[serde(default)]
    pub conflict_upload: ConflictDefault,
    /// What a download does when the file is already on this machine.
    #[serde(default)]
    pub conflict_download: ConflictDefault,
    /// Where "remember this password" puts it. Only consulted when
    /// `save_passwords` is on; off means nowhere, whichever this says.
    #[serde(default)]
    pub password_store: PasswordStore,
    /// How many transfers run at the same time. One is what the engine has
    /// always done, and stays the default: parallelism multiplies the failure
    /// modes (per-host session limits, interleaved progress) and is worth
    /// having only once somebody asks for it. Clamped by
    /// [`Settings::transfers_at_once`]; the raw field is kept so a file that
    /// says `20` is read back as `20` rather than silently rewritten.
    #[serde(default = "one")]
    pub transfers_at_once: u32,
    /// The command that opens a file for editing in place. Empty means the
    /// desktop's own default application for that file type.
    ///
    /// Empty by default, and deliberately not `$EDITOR`. `$EDITOR` is a
    /// *terminal* program on most people's machines, and a GTK application
    /// launching `vim` with no terminal to put it in produces nothing at all —
    /// a feature that silently does nothing is worse than one that is not
    /// offered. The desktop's default is the answer a user has already given
    /// for "what opens a .conf file", and someone who wants a specific editor
    /// says so here.
    ///
    /// The text is a command line, not a path: `code --wait` and
    /// `gnome-text-editor` are both things people type. A `%f` in it is
    /// replaced by the file; without one the file is appended.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub editor: String,
    /// False when the file on disk could not be read. Never serialised: it is a
    /// fact about this run, not about the settings.
    #[serde(skip)]
    read_only: bool,
}

/// serde's default for a count that was never written: the behaviour before
/// the field existed.
const fn one() -> u32 {
    1
}

/// serde's default for a flag whose *off* state is the unusual one, so a file
/// written before the field existed reads as on rather than as a preference
/// nobody expressed.
const fn yes() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: Theme::default(),
            save_passwords: true,
            keep_replaced_mb: DEFAULT_KEEP_MB,
            // Both off: the dual pane is the documented default
            // and the comfortable row height is what
            // the design draws.
            single_pane: false,
            pane_mode_chosen: false,
            hints: true,
            dense: false,
            bookmarks_collapsed: true,
            playful_progress: true,
            queue_height: 0,
            reopen_tabs: false,
            shortcuts: Shortcuts::new(),
            speed_limits_on: false,
            speed_limit_kb: 0,
            bandwidth_schedule: BandwidthSchedule::default(),
            host_speed_limit_kb: BTreeMap::new(),
            conflict_upload: ConflictDefault::Ask,
            conflict_download: ConflictDefault::Ask,
            password_store: PasswordStore::Keyring,
            transfers_at_once: 1,
            editor: String::new(),
            read_only: false,
        }
    }
}

impl Settings {
    /// Where the file lives: `$XDG_CONFIG_HOME/owlery/settings.json`.
    #[must_use]
    pub fn path() -> Option<PathBuf> {
        directories::ProjectDirs::from("io", "owlery", "owlery")
            .map(|d| d.config_dir().join("settings.json"))
    }

    /// The ceiling in bytes, for the engine to compare a file size against.
    #[must_use]
    pub fn keep_replaced_bytes(&self) -> u64 {
        self.keep_replaced_mb.saturating_mul(1024 * 1024)
    }

    /// How fast `host` may transfer right now, in bytes per second, or `None`
    /// for as fast as it will go.
    ///
    /// Three settings, one answer, decided here rather than in the engine so
    /// the window and the daemon cannot come to different views of what the
    /// user asked for. The rules, and why:
    ///
    /// * **The toggle wins over everything.** Off means nothing is capped, and
    ///   the numbers are kept exactly as they were — that is what makes it a
    ///   switch rather than a second way of typing zero.
    /// * **A host with a cap of its own uses it, and a host without uses the
    ///   global one.** The alternative — a global that only applies to hosts
    ///   nobody has named — makes "limit my uploads" a promise that quietly
    ///   stops covering each new site as it is added, which is the shape of
    ///   bug people report as "the limit does not work".
    /// * **Zero means no limit at either level**, so a host can be listed with
    ///   a zero to run flat out while everything else stays capped. A cap of
    ///   literally zero bytes a second is a transfer that never finishes, which
    ///   is not something anybody asks a settings screen for; "unlimited" is.
    ///   It is also why the per-host value is consulted by *presence* and not
    ///   by being non-zero — otherwise there would be no way to say it.
    #[must_use]
    pub fn speed_limit_bytes(&self, host: &str) -> Option<NonZeroU64> {
        if !self.speed_limits_on {
            return None;
        }
        let kb = self
            .host_speed_limit_kb
            .get(host)
            .copied()
            .unwrap_or(self.speed_limit_kb);
        NonZeroU64::new(kb.saturating_mul(1024))
    }

    /// How many transfers may run at once, held to `1..=MAX_TRANSFERS_AT_ONCE`.
    ///
    /// Zero is read as one rather than as "none": a hand-edited zero would
    /// otherwise stop the queue dead with nothing on screen saying why.
    #[must_use]
    pub fn transfers_at_once(&self) -> u32 {
        self.transfers_at_once.clamp(1, MAX_TRANSFERS_AT_ONCE)
    }

    /// What to do about a clash in `direction`, where `uploading` says which.
    #[must_use]
    pub fn conflict_default(&self, uploading: bool) -> ConflictDefault {
        if uploading {
            self.conflict_upload
        } else {
            self.conflict_download
        }
    }

    /// True when the file could not be parsed, so nothing may be written back.
    #[must_use]
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Read the settings from the usual place, falling back to the defaults.
    ///
    /// Deliberately quiet: this is called from the daemon at the moment a
    /// setting is needed, where there is nobody to tell and the right answer to
    /// an unreadable file is the safe default rather than a failed transfer.
    /// The window uses [`Settings::load`] instead, which reports.
    #[must_use]
    pub fn current() -> Settings {
        match Settings::path() {
            Some(path) => Settings::load(&path).0,
            None => Settings::default(),
        }
    }

    /// Read the settings, and say what went wrong if anything did.
    ///
    /// A missing file is the defaults: never having opened the settings screen
    /// is not an error. A file that will not parse is the defaults **marked
    /// read-only**, so the screen can say so and cannot silently overwrite a
    /// hand-edited file the user is halfway through fixing — the same rule the
    /// bookmarks file gets, and for the same reason.
    pub fn load(path: &Path) -> (Settings, Option<String>) {
        let body = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Settings::default(), None),
            Err(e) => {
                return (
                    Settings {
                        read_only: true,
                        ..Settings::default()
                    },
                    Some(format!("could not read {}: {e}", path.display())),
                )
            }
        };
        match serde_json::from_slice::<Settings>(&body) {
            Ok(settings) => (settings, None),
            Err(e) => (
                Settings {
                    read_only: true,
                    ..Settings::default()
                },
                Some(format!("{} is not readable: {e}", path.display())),
            ),
        }
    }

    /// Write the settings, or refuse to.
    ///
    /// Temp file, fsync, rename, and an outright refusal when the load was
    /// read-only — the same shape as the queue and the bookmarks, so a crash
    /// mid-write leaves the old file and a parse error can never become data
    /// loss on the next click.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::other(
                "refusing to overwrite a settings file that could not be read",
            ));
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_the_behaviour_owlery_already_had() {
        // Adding a settings file must not change what an existing install does.
        let s = Settings::default();
        assert_eq!(s.theme, Theme::System);
        assert!(s.save_passwords);
        assert_eq!(s.keep_replaced_bytes(), 256 * 1024 * 1024);
        // Nothing is throttled until somebody says so.
        assert!(!s.speed_limits_on);
        assert_eq!(s.speed_limit_bytes("anywhere"), None);
        // The dialog asks, in both directions; passwords go to the keyring;
        // one transfer at a time. Each is what the code did before the
        // setting existed.
        assert_eq!(s.conflict_upload, ConflictDefault::Ask);
        assert_eq!(s.conflict_download, ConflictDefault::Ask);
        assert_eq!(s.password_store, PasswordStore::Keyring);
        assert_eq!(s.transfers_at_once(), 1);
    }

    #[test]
    fn the_transfer_count_is_held_between_one_and_the_ceiling() {
        let mut s = Settings {
            transfers_at_once: 0,
            ..Settings::default()
        };
        assert_eq!(s.transfers_at_once(), 1, "zero would stop the queue");
        s.transfers_at_once = 200;
        assert_eq!(s.transfers_at_once(), MAX_TRANSFERS_AT_ONCE);
        // The raw value survives: a clamp is a reading, not a rewrite.
        assert_eq!(s.transfers_at_once, 200);
    }

    #[test]
    fn a_conflict_default_is_stored_as_words_and_read_per_direction() {
        let s = Settings {
            conflict_upload: ConflictDefault::KeepBoth,
            conflict_download: ConflictDefault::Replace,
            ..Settings::default()
        };
        let json = serde_json::to_string(&s).expect("serialise");
        assert!(json.contains(r#""conflict_upload":"keep-both""#), "{json}");
        assert_eq!(s.conflict_default(true), ConflictDefault::KeepBoth);
        assert_eq!(s.conflict_default(false), ConflictDefault::Replace);
    }

    #[test]
    fn keeping_nothing_is_a_real_answer() {
        let s = Settings {
            keep_replaced_mb: 0,
            ..Settings::default()
        };
        assert_eq!(s.keep_replaced_bytes(), 0);
    }

    #[test]
    fn an_absurd_limit_does_not_wrap_around_to_a_small_one() {
        // A hand-edited file can say anything, and a ceiling that overflowed to
        // near zero would quietly stop keeping copies.
        let s = Settings {
            keep_replaced_mb: u64::MAX,
            ..Settings::default()
        };
        assert_eq!(s.keep_replaced_bytes(), u64::MAX);
    }

    #[test]
    fn a_file_missing_a_field_keeps_the_default_for_it() {
        // The file is hand-editable and older versions of it will exist.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, br#"{ "save_passwords": false }"#).expect("write");
        let (s, err) = Settings::load(&path);
        assert!(err.is_none());
        assert!(!s.save_passwords);
        assert_eq!(
            s.theme,
            Theme::System,
            "untouched fields keep their default"
        );
        assert_eq!(s.keep_replaced_mb, DEFAULT_KEEP_MB);
    }

    #[test]
    fn a_missing_file_is_the_defaults_and_a_broken_one_is_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (fresh, err) = Settings::load(&dir.path().join("nothing-here.json"));
        assert_eq!(fresh, Settings::default());
        assert!(err.is_none() && !fresh.read_only());

        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, b"{ nope").expect("write");
        let (s, err) = Settings::load(&broken);
        assert!(err.is_some(), "the user has to be told");
        assert!(s.read_only());
    }

    #[test]
    fn an_unreadable_file_is_never_overwritten() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, b"{ oops").expect("write");
        let (mut s, _) = Settings::load(&path);
        s.save_passwords = false;
        assert!(s.save(&path).is_err());
        assert_eq!(std::fs::read(&path).expect("still there"), b"{ oops");
    }

    #[test]
    fn a_settings_file_written_before_the_window_options_existed_still_loads() {
        // The rule this project holds everywhere a format grows: a file the
        // previous version wrote must load, and the new fields take their
        // defaults. Losing somebody's keyring choice because the window gained
        // a layout toggle is the class of upgrade surprise that is never worth
        // it.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"theme":"dark","save_passwords":false,"keep_replaced_mb":16}"#,
        )
        .expect("write an old file");

        let (back, err) = Settings::load(&path);
        assert!(err.is_none(), "an old file is not an error: {err:?}");
        assert_eq!(back.theme, Theme::Dark);
        assert!(!back.save_passwords, "the choice that was made survives");
        assert_eq!(back.keep_replaced_mb, 16);
        assert!(!back.single_pane, "and the new ones take their defaults");
        assert!(!back.dense);
        // A file that predates the hint bar has said nothing about it, and the
        // thing it has not said is "hide it".
        assert!(back.hints, "a flag whose default is on must load as on");
        assert!(back.bookmarks_collapsed, "the sidebar starts folded");
        // An install that predates the question has not been asked, so the
        // next launch asks it. Reading an old file as "already chosen" would
        // hide the question from exactly the people it was written for.
        assert!(!back.pane_mode_chosen);
    }

    #[test]
    fn settings_survive_the_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        // Every field set away from its default, so a field that stopped
        // being written would fail this rather than round-tripping its own
        // absence.
        let mut shortcuts = Shortcuts::new();
        shortcuts.set("new-folder", "ctrl+shift+m");
        let s = Settings {
            theme: Theme::Dark,
            save_passwords: false,
            keep_replaced_mb: 16,
            single_pane: true,
            pane_mode_chosen: true,
            hints: false,
            dense: true,
            bookmarks_collapsed: false,
            playful_progress: false,
            queue_height: 240,
            reopen_tabs: true,
            shortcuts,
            speed_limits_on: true,
            speed_limit_kb: 500,
            bandwidth_schedule: BandwidthSchedule {
                enabled: true,
                start_minute: 600,
                end_minute: 1200,
                limit_kb: 64,
                pause_outside: false,
            },
            host_speed_limit_kb: BTreeMap::from([("prod".to_owned(), 0)]),
            conflict_upload: ConflictDefault::Skip,
            conflict_download: ConflictDefault::KeepBoth,
            password_store: PasswordStore::Vault,
            transfers_at_once: 3,
            editor: "code --wait %f".to_owned(),
            read_only: false,
        };
        s.save(&path).expect("save");
        let (back, err) = Settings::load(&path);
        assert!(err.is_none());
        assert_eq!(back, s);
    }

    /// The one rule the whole feature turns on, spelled out case by case.
    #[test]
    fn the_switch_wins_and_a_host_beats_the_global() {
        let mut s = Settings {
            speed_limit_kb: 500,
            host_speed_limit_kb: BTreeMap::from([
                ("prod".to_owned(), 100),
                // Listed with a zero on purpose: this host is the fast one.
                ("backup".to_owned(), 0),
            ]),
            ..Settings::default()
        };

        // Off is off, whatever the numbers say, and the numbers survive it.
        assert_eq!(s.speed_limit_bytes("prod"), None);
        assert_eq!(s.speed_limit_bytes("anything"), None);
        assert_eq!(s.speed_limit_kb, 500, "the switch must not eat the numbers");

        s.speed_limits_on = true;
        assert_eq!(
            s.speed_limit_bytes("prod").map(NonZeroU64::get),
            Some(100 * 1024),
            "a host with a cap of its own uses it"
        );
        assert_eq!(
            s.speed_limit_bytes("a-host-nobody-has-named")
                .map(NonZeroU64::get),
            Some(500 * 1024),
            "and one without falls to the global, or the global covers nothing \
             the day after it is set"
        );
        assert_eq!(
            s.speed_limit_bytes("backup"),
            None,
            "a host listed with a zero runs flat out — that is the only way to \
             say it, and it is a thing people mean"
        );

        // No global set is the other half: named hosts only.
        s.speed_limit_kb = 0;
        assert_eq!(s.speed_limit_bytes("anything"), None);
        assert_eq!(
            s.speed_limit_bytes("prod").map(NonZeroU64::get),
            Some(100 * 1024)
        );
    }

    #[test]
    fn an_absurd_speed_limit_does_not_wrap_around_to_a_crawl() {
        // Hand-edited, and a cap that overflowed to a few bytes a second would
        // stop every transfer on the machine for a reason nothing would explain.
        let s = Settings {
            speed_limits_on: true,
            speed_limit_kb: u64::MAX,
            ..Settings::default()
        };
        assert_eq!(
            s.speed_limit_bytes("anywhere").map(NonZeroU64::get),
            Some(u64::MAX)
        );
    }

    #[test]
    fn a_settings_file_written_before_speed_limits_existed_still_loads() {
        // Not merely that it parses: it has to mean "no limits", because the
        // alternative is an upgrade that silently throttles somebody.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            br#"{ "theme": "dark", "save_passwords": false, "keep_replaced_mb": 64 }"#,
        )
        .expect("write");
        let (s, err) = Settings::load(&path);
        assert!(err.is_none());
        assert_eq!(s.keep_replaced_mb, 64, "the old fields still read");
        assert!(!s.speed_limits_on);
        assert!(s.host_speed_limit_kb.is_empty());
        assert_eq!(s.speed_limit_bytes("prod"), None);
    }

    #[test]
    fn a_settings_file_written_before_shortcuts_existed_still_loads() {
        // The whole of backward compatibility for this feature: every install
        // that already exists has a file with no `shortcuts` key in it, and it
        // must come up with the default keymap rather than read-only.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            br#"{ "theme": "dark", "save_passwords": true, "keep_replaced_mb": 256 }"#,
        )
        .expect("write");
        let (s, err) = Settings::load(&path);
        assert!(err.is_none() && !s.read_only());
        assert!(s.shortcuts.is_empty(), "no overrides means the defaults");
    }

    #[test]
    fn an_unreadable_shortcut_entry_costs_that_entry_and_nothing_else() {
        // `"delete": 5` is a hand-editing slip, or a value some future version
        // writes as an object. As a plain map it would be a parse error, and a
        // parse error takes the file read-only — so one bad line would revert
        // the theme, the keyring choice and the snapshot ceiling as well, and
        // then refuse to save any of them.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            br#"{ "keep_replaced_mb": 8, "shortcuts": { "delete": 5, "rename": "f4" } }"#,
        )
        .expect("write");
        let (s, err) = Settings::load(&path);
        assert!(err.is_none(), "the rest of the file is fine");
        assert!(!s.read_only(), "and can still be saved");
        assert_eq!(s.keep_replaced_mb, 8);
        assert_eq!(s.shortcuts.get("rename"), Some("f4"));
        assert_eq!(s.shortcuts.get("delete"), None);
    }

    #[test]
    fn an_empty_binding_is_kept_because_it_is_something_the_user_said() {
        // "This action has no shortcut" and "I never mentioned this action" are
        // different statements, and only the first can take a key away from a
        // default. Trimming empties out here would make the first unsayable.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, br#"{ "shortcuts": { "delete": "" } }"#).expect("write");
        let (s, _) = Settings::load(&path);
        assert_eq!(s.shortcuts.get("delete"), Some(""));
    }

    #[test]
    fn a_user_with_no_overrides_writes_the_file_the_previous_version_wrote() {
        // Adding a field must not rewrite everyone's settings file on the next
        // save; an older Owlery has to keep reading it.
        let json = serde_json::to_string(&Settings::default()).expect("serialise");
        assert!(!json.contains("shortcuts"), "{json}");
    }

    #[test]
    fn a_theme_is_stored_as_a_word_not_a_number() {
        // The file is meant to be hand-editable; `"theme": 2` is not.
        let s = Settings {
            theme: Theme::Dark,
            ..Settings::default()
        };
        let json = serde_json::to_string(&s).expect("serialise");
        assert!(json.contains(r#""theme":"dark""#), "{json}");
    }
}
