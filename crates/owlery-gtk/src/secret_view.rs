// SPDX-License-Identifier: GPL-3.0-or-later

//! What a credential prompt says.
//!
//! `ssh` hands us one line of its own text — "deploy@prod's password:", "Enter
//! passphrase for key '/home/u/.ssh/id_ed25519':" — and the host it is about.
//! Turning that into something a person can act on is a decision, so it lives
//! here and is tested without a display.
//!
//! One claim in here is load-bearing and must not drift from the code: the
//! prompt tells the user what will happen to the secret, and it has to be true.
//! Unticked — the default — it is held in memory by the daemon and goes nowhere
//! else. Ticked, it goes to the configured store. Both sentences are asserted by
//! tests, and the sentence changes as the box is ticked, so the user reads the
//! consequence of the choice they are actually making rather than a general
//! statement about the software.
//!
//! The vault adds two prompts that are not ssh's at all: choosing a master
//! password for a new vault, and typing it to open an existing one. The
//! daemon marks them with a reserved tag (`owlery_daemon::vault::TAG`) and
//! says which in the prompt string; everything about how they read is decided
//! here. The create prompt has the one rule a password-confirmation dialog
//! exists for — the two fields must agree — and it is a function, not a
//! widget, so the sentence a mismatch produces is pinned by a test.

use owlery_daemon::vault;

/// What is being asked for. Changes the wording, and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An account password on the server.
    Password,
    /// A passphrase unlocking a local private key.
    Passphrase,
    /// The private half of an S3 credential pair.
    SecretKey,
    /// Something else ssh wants. Shown verbatim rather than guessed at.
    Other,
    /// Choose a master password for a vault that does not exist yet.
    VaultCreate,
    /// Open the vault. `wrong` when the last attempt did not.
    VaultUnlock { wrong: bool },
    /// A new master password for a vault that is open. Create-shaped — asked
    /// twice — but the sentence has to say what happens to what is inside.
    VaultRekey,
}

impl Kind {
    /// Whether this prompt is about the vault rather than a host.
    #[must_use]
    pub const fn is_vault(self) -> bool {
        matches!(
            self,
            Kind::VaultCreate | Kind::VaultUnlock { .. } | Kind::VaultRekey
        )
    }

    /// Whether the dialog offers to remember the answer.
    ///
    /// Not for the vault: the master password is what *does* the remembering,
    /// and a box offering to store it somewhere would be offering to store the
    /// key beside the lock. Not for [`Kind::Other`] either: the daemon never
    /// keeps an answer to a prompt it cannot place (`secrets::slot`), so a
    /// ticked box there would be a promise nobody keeps.
    #[must_use]
    pub const fn offers_remember(self) -> bool {
        self.remember_label(true).is_some()
    }

    /// A disabled store should never offer a choice that cannot be honoured.
    #[must_use]
    pub const fn remember_label(self, saving_enabled: bool) -> Option<&'static str> {
        if !saving_enabled {
            return None;
        }
        match self {
            Kind::Password => Some("Remember this password"),
            Kind::Passphrase => Some("Remember this passphrase"),
            Kind::SecretKey => Some("Remember this secret access key"),
            _ => None,
        }
    }

    /// Whether the dialog asks for the answer twice.
    ///
    /// Only when choosing one. A password typed once into a field that hides
    /// it is a password the user may not know they mistyped, and a vault whose
    /// master password nobody knows cannot be opened by anyone — including us.
    #[must_use]
    pub const fn confirms(self) -> bool {
        matches!(self, Kind::VaultCreate | Kind::VaultRekey)
    }
}

/// A prompt, ready to render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub kind: Kind,
    pub title: String,
    /// ssh's own words, tidied. The authority on what is actually being asked.
    pub detail: String,
}

/// What will happen to the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retention {
    /// The default. Held by the daemon until it stops, and written nowhere.
    Session,
    /// Stored in the desktop's keyring, and still there after a reboot.
    Keyring,
    /// Stored in Owlery's own encrypted file, under the master password.
    Vault,
}

impl Retention {
    /// What ticking the box means, given where the settings say a password
    /// goes. The sentence has to follow the setting or it stops being true.
    #[must_use]
    pub const fn of(store: owlery_settings::PasswordStore) -> Retention {
        match store {
            owlery_settings::PasswordStore::Keyring => Retention::Keyring,
            owlery_settings::PasswordStore::Vault => Retention::Vault,
        }
    }
}

/// The sentence under the field.
///
/// Written in the future tense of the *current* choice, not as a general claim
/// about Owlery: the box is a decision, and the line beneath it should say what
/// that decision does.
#[must_use]
pub fn retention_sentence(retention: Retention) -> String {
    match retention {
        Retention::Session => "Kept in memory by the transfer service and never written to disk. \
             The service keeps running when you close the window."
            .to_owned(),
        Retention::Keyring => {
            "Saved in your system keyring, where your other passwords live.".to_owned()
        }
        Retention::Vault => {
            "Saved in Owlery's vault on this computer, locked with your master password.".to_owned()
        }
    }
}

/// The sentence under the fields when a master password is being chosen.
///
/// Says what the vault is and, above all, what a forgotten master password
/// costs: there is no recovery, on purpose, and the moment to learn that is
/// before choosing one rather than after.
#[must_use]
pub const fn vault_create_sentence() -> &'static str {
    "This locks a file on this computer where Owlery keeps the passwords you ask it \
     to remember. It is encrypted with this password, and Owlery cannot open it \
     without it — there is no way to recover a forgotten master password."
}

/// Whether the two fields of a create prompt make a master password yet.
///
/// The button stays off until they do, and the reason is written under the
/// fields rather than left to a disabled button: a button that will not press
/// with no word why is a dialog people close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// Nothing typed yet, or only in one field. Not an error to announce.
    Incomplete,
    /// Both typed, and they differ.
    Mismatch,
}

impl Readiness {
    #[must_use]
    pub fn of(first: &str, second: &str) -> Readiness {
        if first.is_empty() || second.is_empty() {
            Readiness::Incomplete
        } else if first == second {
            Readiness::Ready
        } else {
            Readiness::Mismatch
        }
    }

    /// The line to show, if any.
    #[must_use]
    pub const fn note(self) -> Option<&'static str> {
        match self {
            Readiness::Ready | Readiness::Incomplete => None,
            Readiness::Mismatch => Some("The two passwords are not the same."),
        }
    }

    #[must_use]
    pub const fn ready(self) -> bool {
        matches!(self, Readiness::Ready)
    }
}

impl Prompt {
    #[must_use]
    pub fn of(tag: &str, raw: &str) -> Prompt {
        if tag == vault::TAG {
            return Prompt::vault(raw.trim());
        }
        let text = raw.trim().trim_end_matches(':').trim().to_owned();
        // Only ssh's own line is about a key on this computer. A server's
        // keyboard-interactive prompt arrives prefixed `(user@host)` and may say
        // anything, including "Enter passphrase for key"; calling that a local
        // key would tell the user it is safe to type their passphrase into a
        // box whose answer goes to the server. Use the daemon's exact rule
        // on the original line, including the trailing punctuation.
        let kind = match owlery_daemon::secrets::slot(tag, raw) {
            None => Kind::Other,
            Some(slot) if slot != tag => Kind::Passphrase,
            Some(_) if text.starts_with("S3 secret access key for ") => Kind::SecretKey,
            Some(_) => Kind::Password,
        };

        let host = if tag.trim().is_empty() {
            "this server".to_owned()
        } else {
            crate::connect_view::shown_host(tag)
        };
        let title = match kind {
            Kind::Password => format!("{host} wants a password"),
            Kind::SecretKey => format!("A secret access key for {host}"),
            // Not the host's doing: the key is on this machine, and saying
            // otherwise sends people to check the server.
            Kind::Passphrase => "A key on this computer is locked".to_owned(),
            Kind::Other => format!("{host} is asking for something"),
            // Built by `vault`, which returned above.
            Kind::VaultCreate | Kind::VaultUnlock { .. } | Kind::VaultRekey => {
                unreachable!("vault prompts are recognised by tag before this")
            }
        };

        Prompt {
            kind,
            title,
            // Never empty: a prompt with no question is a box with no reason to
            // exist, and ssh's silence is not the user's problem to interpret.
            detail: if text.is_empty() {
                format!("ssh asked for a credential for {host} without saying which.")
            } else {
                text
            },
        }
    }

    /// A question about the vault. `raw` is the daemon's word for which.
    ///
    /// An unrecognised word is treated as an unlock: it is the arm that asks
    /// for something the user already has, so a daemon newer than this window
    /// gets a usable dialog rather than a blank one.
    fn vault(raw: &str) -> Prompt {
        match raw {
            vault::PROMPT_CREATE => Prompt {
                kind: Kind::VaultCreate,
                title: "Choose a master password".to_owned(),
                detail: "You asked Owlery to remember a password, and Settings keeps \
                         remembered passwords in Owlery's own vault. The first time, a master \
                         password is chosen to lock it."
                    .to_owned(),
            },
            vault::PROMPT_REKEY => Prompt {
                kind: Kind::VaultRekey,
                title: "Choose a new master password".to_owned(),
                detail: "Every password in the vault is sealed again under it, and the old \
                         master password stops working the moment this one is set. There is \
                         still no way to recover a forgotten one."
                    .to_owned(),
            },
            vault::PROMPT_UNLOCK_REKEY => Prompt {
                kind: Kind::VaultUnlock { wrong: false },
                title: "Unlock the vault to change its master password".to_owned(),
                detail: "The current master password first; the new one is chosen next.".to_owned(),
            },
            vault::PROMPT_UNLOCK_WRONG => Prompt {
                kind: Kind::VaultUnlock { wrong: true },
                title: "That did not open the vault".to_owned(),
                detail: "Try the master password again. After a few wrong tries Owlery \
                         will ask for the server's password directly instead."
                    .to_owned(),
            },
            _ => Prompt {
                kind: Kind::VaultUnlock { wrong: false },
                title: "Unlock Owlery's vault".to_owned(),
                detail: "A password you asked Owlery to remember is in the vault. Its \
                         master password opens it for the rest of this session."
                    .to_owned(),
            },
        }
    }

    /// The label on the button that submits.
    /// The hint in the first field, when the field is empty.
    #[must_use]
    pub const fn placeholder(&self) -> Option<&'static str> {
        match self.kind {
            Kind::VaultCreate => Some("Master password"),
            Kind::VaultRekey => Some("New master password"),
            _ => None,
        }
    }

    #[must_use]
    pub const fn confirm_label(&self) -> &'static str {
        match self.kind {
            Kind::Passphrase | Kind::VaultUnlock { .. } => "Unlock",
            Kind::VaultCreate => "Create vault",
            Kind::VaultRekey => "Change master password",
            _ => "Connect",
        }
    }

    /// The window title.
    #[must_use]
    pub const fn window_title(&self) -> &'static str {
        if self.kind.is_vault() {
            "Master password"
        } else {
            "Credential needed"
        }
    }
}

/// What Settings says about the vault, above the buttons that act on it.
#[must_use]
pub fn vault_summary(exists: bool, entries: u32, unlocked: bool) -> String {
    if !exists {
        return "No vault yet — one is created the first time a password is remembered.".to_owned();
    }
    let held = match entries {
        0 => "nothing yet".to_owned(),
        1 => "1 password".to_owned(),
        n => format!("{n} passwords"),
    };
    let state = if unlocked {
        "unlocked for this session"
    } else {
        "locked"
    };
    format!("The vault holds {held}, and is {state}.")
}

/// The question before the vault is removed. Alarming when it would forget
/// something: an empty vault going is not a loss, and the danger tone is
/// reserved for losses (`files_view::Confirm::alarming` says why).
#[must_use]
pub fn vault_remove_confirm(entries: u32) -> crate::files_view::Confirm {
    let (detail, label) = match entries {
        0 => (
            "It holds no passwords, so nothing is forgotten with it. A new one is created \
             the next time a password is remembered."
                .to_owned(),
            "Remove the empty vault".to_owned(),
        ),
        1 => (
            "The one password it holds is forgotten with it. Owlery will ask for that \
             password again, and offer to remember it wherever Settings says."
                .to_owned(),
            "Forget 1 password and remove the vault".to_owned(),
        ),
        n => (
            format!(
                "The {n} passwords it holds are forgotten with it. Owlery will ask for \
                 each again, and offer to remember them wherever Settings says."
            ),
            format!("Forget {n} passwords and remove the vault"),
        ),
    };
    crate::files_view::Confirm {
        title: "Remove the vault?".to_owned(),
        detail,
        warning: if entries == 0 {
            "The master password is no longer needed for anything.".to_owned()
        } else {
            "There is no undo for this: the passwords are not kept anywhere else.".to_owned()
        },
        confirm_label: label,
        alarming: entries > 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rekey_prompt_is_asked_twice_and_says_the_old_password_stops_working() {
        let p = Prompt::of(vault::TAG, vault::PROMPT_REKEY);
        assert_eq!(p.kind, Kind::VaultRekey);
        assert!(p.kind.confirms(), "a new password is typed twice");
        assert!(!p.kind.offers_remember());
        assert!(p.detail.contains("stops working"), "{}", p.detail);
        assert_eq!(p.confirm_label(), "Change master password");
    }

    #[test]
    fn the_unlock_before_a_rekey_says_why_it_is_asking() {
        let p = Prompt::of(vault::TAG, vault::PROMPT_UNLOCK_REKEY);
        assert_eq!(p.kind, Kind::VaultUnlock { wrong: false });
        assert!(
            p.title.contains("change its master password"),
            "{}",
            p.title
        );
        assert_eq!(p.placeholder(), None);
        assert_eq!(
            Prompt::of(vault::TAG, vault::PROMPT_REKEY).placeholder(),
            Some("New master password")
        );
    }

    #[test]
    fn the_vault_summary_says_what_is_held_and_whether_it_is_open() {
        assert!(vault_summary(false, 0, false).starts_with("No vault yet"));
        assert_eq!(
            vault_summary(true, 1, true),
            "The vault holds 1 password, and is unlocked for this session."
        );
        assert_eq!(
            vault_summary(true, 3, false),
            "The vault holds 3 passwords, and is locked."
        );
    }

    #[test]
    fn removing_a_vault_is_alarming_only_when_it_forgets_something() {
        let empty = vault_remove_confirm(0);
        assert!(!empty.alarming);
        assert_eq!(empty.confirm_label, "Remove the empty vault");
        let two = vault_remove_confirm(2);
        assert!(two.alarming);
        assert_eq!(two.confirm_label, "Forget 2 passwords and remove the vault");
        assert!(two.detail.contains("2 passwords"));
        assert!(two.warning.contains("no undo"));
    }

    #[test]
    fn a_server_password_names_the_server() {
        let p = Prompt::of("prod", "deploy@prod's password:");
        assert_eq!(p.kind, Kind::Password);
        assert_eq!(p.title, "prod wants a password");
        // ssh's own words, minus the trailing colon that belongs to a terminal.
        assert_eq!(p.detail, "deploy@prod's password");
        assert_eq!(p.confirm_label(), "Connect");
    }

    #[test]
    fn a_key_passphrase_does_not_blame_the_server() {
        // The key is on this machine. A title saying the server wants something
        // sends people to check the server, which is the wrong place entirely.
        let p = Prompt::of(
            "prod",
            "Enter passphrase for key '/home/u/.ssh/id_ed25519':",
        );
        assert_eq!(p.kind, Kind::Passphrase);
        assert_eq!(p.title, "A key on this computer is locked");
        assert!(
            p.detail.contains("id_ed25519"),
            "the path identifies which key"
        );
        assert_eq!(p.confirm_label(), "Unlock");
    }

    #[test]
    fn a_server_cannot_pass_its_prompt_off_as_a_local_key() {
        // ssh prefixes a server's keyboard-interactive text with (user@host).
        // That text is the server's to choose, so naming it a local key would
        // invite the user to type their passphrase to the server.
        let p = Prompt::of(
            "prod",
            "(deploy@prod) Enter passphrase for key '/home/u/.ssh/id_ed25519':",
        );
        assert_eq!(p.kind, Kind::Other);
        assert!(
            p.title.contains("prod"),
            "it says who is asking: {}",
            p.title
        );
        assert!(!p.kind.offers_remember(), "and the answer is not kept");
    }

    #[test]
    fn something_unrecognised_is_shown_rather_than_guessed_at() {
        let p = Prompt::of("prod", "Verification code:");
        assert_eq!(p.kind, Kind::Other);
        assert_eq!(p.detail, "Verification code");
        assert!(p.title.contains("prod"));
    }

    #[test]
    fn one_time_and_replacement_passwords_must_not_offer_to_remember() {
        for line in [
            "(deploy@prod) One-time password (OATH) for 'deploy':",
            "New password:",
            "Repeat new password:",
            "Enter passphrase for key 'unfinished",
        ] {
            let p = Prompt::of("prod", line);
            assert_eq!(p.kind, Kind::Other, "{line}");
            assert!(!p.kind.offers_remember());
        }
    }

    #[test]
    fn s3_offers_to_remember_the_secret_access_key() {
        let p = Prompt::of(
            "s3://TEST@bucket.example/test",
            "S3 secret access key for TEST at https://bucket.example",
        );
        assert!(p.kind.offers_remember());
        assert_eq!(
            p.kind.remember_label(true),
            Some("Remember this secret access key")
        );
        assert!(p.title.contains("secret access key"));
        assert!(!p.title.contains("password"));
    }

    #[test]
    fn turning_off_saving_leaves_no_box_that_can_promise_to_save() {
        for kind in [Kind::Password, Kind::Passphrase, Kind::SecretKey] {
            assert!(kind.remember_label(false).is_none());
            assert!(kind.remember_label(true).is_some());
        }
        assert!(Kind::Other.remember_label(true).is_none());
    }

    #[test]
    fn an_empty_prompt_still_says_something() {
        // A box with no question is a box with no reason to exist, and ssh
        // saying nothing is not the user's problem to interpret.
        let p = Prompt::of("prod", "   ");
        assert!(!p.detail.is_empty());
        assert!(p.detail.contains("prod"));
    }

    #[test]
    fn a_missing_host_does_not_render_as_a_blank() {
        let p = Prompt::of("", "password:");
        assert_eq!(p.title, "this server wants a password");
        assert!(!p.title.contains("  "));
    }

    #[test]
    fn the_default_promises_nothing_is_written_anywhere() {
        // The box starts unticked, so this is the sentence most users will read.
        // It is true because the daemon holds the secret in a `HashMap` and
        // stores only when told to.
        let line = retention_sentence(Retention::Session);
        assert!(
            line.contains("service"),
            "the service can outlive the window"
        );
        assert!(line.contains("memory"));
        assert!(line.contains("never written to disk"));
        assert!(
            !line.to_lowercase().contains("keyring"),
            "unticked means nothing is stored — do not mention one"
        );
    }

    #[test]
    fn the_vault_prompts_are_recognised_by_tag_and_word() {
        // The daemon marks the question with a tag no ssh alias can carry, and
        // says which question in the prompt. Both halves have to agree with
        // `owlery_daemon::vault`, which is why they are read from it.
        let create = Prompt::of(vault::TAG, vault::PROMPT_CREATE);
        assert_eq!(create.kind, Kind::VaultCreate);
        assert!(create.kind.confirms(), "a new password is typed twice");
        assert!(!create.kind.offers_remember());
        assert_eq!(create.confirm_label(), "Create vault");

        let unlock = Prompt::of(vault::TAG, vault::PROMPT_UNLOCK);
        assert_eq!(unlock.kind, Kind::VaultUnlock { wrong: false });
        assert!(!unlock.kind.confirms());
        assert!(!unlock.kind.offers_remember());
        assert_eq!(unlock.confirm_label(), "Unlock");

        let again = Prompt::of(vault::TAG, vault::PROMPT_UNLOCK_WRONG);
        assert_eq!(again.kind, Kind::VaultUnlock { wrong: true });
        assert_ne!(again.title, unlock.title, "a wrong try has to be said");

        // A host that happened to be *named* like the prompt word is a host.
        assert_eq!(Prompt::of("create", "password:").kind, Kind::Password);
    }

    #[test]
    fn a_master_password_is_ready_only_when_typed_the_same_twice() {
        assert_eq!(Readiness::of("", ""), Readiness::Incomplete);
        assert_eq!(Readiness::of("abc", ""), Readiness::Incomplete);
        assert_eq!(Readiness::of("", "abc"), Readiness::Incomplete);
        assert_eq!(Readiness::of("abc", "abd"), Readiness::Mismatch);
        assert_eq!(Readiness::of("abc", "abc"), Readiness::Ready);
        // Only the mismatch is worth a sentence: half-typed is not a mistake.
        assert!(Readiness::Incomplete.note().is_none());
        assert!(Readiness::Mismatch.note().is_some());
        assert!(Readiness::Ready.ready());
        assert!(!Readiness::Mismatch.ready());
    }

    #[test]
    fn choosing_a_master_password_is_told_there_is_no_way_back() {
        // The one thing a person must know before choosing one. Pinned so a
        // rewording cannot soften it away.
        let line = vault_create_sentence().to_lowercase();
        assert!(line.contains("cannot"));
        assert!(line.contains("recover"));
    }

    #[test]
    fn the_vault_sentence_follows_the_setting() {
        // The promise under the box has to match where the daemon will put
        // the password, and the daemon reads the same setting.
        use owlery_settings::PasswordStore;
        assert_eq!(Retention::of(PasswordStore::Keyring), Retention::Keyring);
        assert_eq!(Retention::of(PasswordStore::Vault), Retention::Vault);
        let vaulted = retention_sentence(Retention::Vault).to_lowercase();
        assert!(vaulted.contains("vault"));
        assert!(vaulted.contains("master password"));
        assert!(!vaulted.contains("keyring"));
        assert_ne!(
            vaulted,
            retention_sentence(Retention::Keyring).to_lowercase()
        );
    }

    #[test]
    fn ticking_the_box_says_where_it_goes() {
        // The two sentences must be different, or the box appears to do
        // nothing and the user has no way to tell what they chose.
        let stored = retention_sentence(Retention::Keyring);
        assert!(stored.to_lowercase().contains("keyring"));
        assert_ne!(stored, retention_sentence(Retention::Session));
    }
}
