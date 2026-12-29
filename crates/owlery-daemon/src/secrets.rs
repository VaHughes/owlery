// SPDX-License-Identifier: GPL-3.0-or-later

//! Where secrets live while Owlery is running.
//!
//! `ssh` asks for a password or a key passphrase by running the program named
//! in `SSH_ASKPASS` and reading one line from its stdout. That is the only hook
//! it offers, and it is the reason this exists at all: without it a
//! password-authenticated host cannot be reached from a GUI at all, which
//! is the whole world of many people who run WordPress sites.
//!
//! **The daemon is the credential authority, not the window.** Two processes run
//! `ssh` — the window, to browse, and the daemon, to transfer — and a design
//! where each held its own copy of a password would prompt the user twice for
//! the same host and keep the secret in two places. So `owlery-askpass` always
//! asks *here*, and the window's role is only to show the question and carry the
//! answer back.
//!
//! **Nothing is stored unless the user says so.** A secret is held in memory for
//! the daemon's lifetime and goes no further; it reaches a store only when the
//! answer arrives with `remember` set, which the prompt leaves off by default.
//! A client people trust with their servers does not store a password because it
//! was convenient.
//!
//! **Two stores, one chosen in Settings.** The OS keyring (`keyring.rs`) is the
//! default. The vault (`vault.rs`) is a file Owlery encrypts itself under a
//! master password, for desktops with no keyring; choosing it means the daemon
//! sometimes has a *second* question for the human — the master password —
//! and that question travels through the same [`Ask`]/[`Secrets::provide`]
//! machinery under the reserved tag [`vault::TAG`], so the window needs no
//! second signal and `owlery-askpass` needs to know nothing about it. The
//! rules for when that question may be asked are strict, and tested: never
//! for a host the vault does not hold, never twice at once, and a refused or
//! repeatedly wrong master password costs only the convenience — the host's
//! password stays in memory and the connection proceeds, exactly as a locked
//! keyring is treated.

//!
//! **An answer is kept for the question it answered, not for the host.** Every
//! prompt `owlery-askpass` relays is sorted into a *slot* ([`slot`]) before
//! anything is looked up: the host's password, or the passphrase of one named
//! key on this machine. Anything else (a one-time code, a question a server
//! made up) is asked every time and never cached or stored. Until 2026-11-21
//! the cache was keyed by host alone and the prompt was never read, so a key
//! passphrase typed once was handed back, unseen, to the next prompt for that
//! host, including a password prompt from a server that had declined the key.
//! That sent the passphrase to the server.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use owlery_settings::PasswordStore;
use tokio::sync::{oneshot, Mutex};

use crate::vault::{self, Vault};

/// How long a question waits for an answer before giving up.
///
/// Long, because the person may be finding the password, and `ssh` is holding a
/// connection open the whole time. Not unbounded, because the asker is a process
/// nobody can see: an `owlery-askpass` waiting for ever is an `ssh` waiting for
/// ever is a queue that never moves and never says why.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(180);

/// How many wrong master passwords are tolerated before the daemon stops
/// asking and keeps the host's password in memory only.
///
/// Three, because that is how many a person who knows the password needs to
/// notice caps lock; more than that and a locked vault becomes a dialog that
/// will not go away, standing between the user and a connection that does not
/// actually need it.
const MASTER_ATTEMPTS: u32 = 3;

type Reply = oneshot::Sender<Option<String>>;

/// A host whose password is in the vault, waiting for the vault to be opened.
struct Lookup {
    tag: String,
    /// ssh's own prompt, kept so that if the vault is never opened the human
    /// can be asked the host's question directly, in ssh's words.
    prompt: String,
    replies: Vec<Reply>,
}

/// Why the master password is being asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Create,
    Unlock,
    /// Unlock, and then ask for a new master password — the user asked to
    /// change it while the vault was locked, and a rekey needs the key in hand.
    UnlockForRekey,
    /// Choose the new master password; the vault is open.
    Rekey,
}

impl Purpose {
    fn prompt(self, attempts: u32) -> &'static str {
        match (self, attempts) {
            (Purpose::Create, _) => vault::PROMPT_CREATE,
            (Purpose::Rekey, _) => vault::PROMPT_REKEY,
            (Purpose::Unlock, 0) => vault::PROMPT_UNLOCK,
            (Purpose::UnlockForRekey, 0) => vault::PROMPT_UNLOCK_REKEY,
            (Purpose::Unlock | Purpose::UnlockForRekey, _) => vault::PROMPT_UNLOCK_WRONG,
        }
    }
}

/// The separator between a host and the rest of a slot name. A control
/// character, so no host name or alias can contain it.
const SLOT_SEP: char = '\u{1f}';

/// Which secret `prompt` asks `tag` for, as the name it is cached and stored
/// under. `None` for a prompt that must be asked every time.
///
/// - `ssh`'s own line for a key on this machine, `Enter passphrase for key
///   '<path>':`, is that key's slot. OpenSSH (8.4 and later) prefixes every
///   keyboard-interactive prompt a *server* sends with `(user@host)`, so a
///   server cannot write this line. With an older ssh it could, which is a
///   limit this cannot remove.
/// - Anything else that mentions a passphrase is `None`: it is not ssh's
///   line, so it is a server's text pretending to be about a local key.
/// - A prompt that asks for a password (`user@host's password:`, a
///   keyboard-interactive `Password:`, and the daemon's own FTP and WebDAV
///   lines) or for an S3 secret key is the host's slot, named by `tag` alone,
///   which is also what everything already stored is under. Answering a
///   server's `Password:` with that host's password tells it nothing it would
///   not be told by password authentication.
/// - Everything else (`Verification code:`, a yes/no question, a server's
///   invention) is `None`.
#[must_use]
pub fn slot(tag: &str, prompt: &str) -> Option<String> {
    let line = prompt.trim();
    if let Some(key) = line
        .strip_prefix("Enter passphrase for key '")
        .and_then(|rest| rest.strip_suffix("':"))
    {
        return Some(format!("{tag}{SLOT_SEP}key {key}"));
    }
    let lower = line.to_lowercase();
    if lower.contains("passphrase") {
        return None;
    }
    // Which password, not merely whether one: any line mentioning a password
    // used to be the host's, so a one-time code prompt (`One-time password
    // (OATH) for 'u':`) or an expired account's `New password:` was answered
    // with the saved password, failed, and cost it (2026-12-09). Only the
    // lines that ask for *the* password are the host's now.
    let asked = lower
        .strip_prefix('(')
        .and_then(|rest| rest.split_once(") "))
        .map_or(lower.as_str(), |(_, rest)| rest)
        .trim_end()
        .trim_end_matches(':')
        .trim_end();
    let the_password = asked == "password"
        || asked.ends_with("'s password")
        || asked.starts_with("password for ")
        || asked.starts_with("webdav password for ")
        || asked.starts_with("s3 secret access key for ");
    the_password.then(|| tag.to_owned())
}

/// The host a slot belongs to.
fn host_of(slot: &str) -> &str {
    slot.split(SLOT_SEP).next().unwrap_or(slot)
}

/// One unanswered question.
enum Pending {
    /// A host's password or a key's passphrase.
    Host {
        /// The slot ([`slot`]) the answer belongs to.
        tag: String,
        /// Original wording for a window that opens after the signal.
        prompt: String,
        /// False for a prompt that has no slot: its answer goes to whoever
        /// asked and nowhere else, never into the cache or a store.
        cacheable: bool,
        /// Everyone waiting on it.
        ///
        /// A list, not one sender: the window's browsing `ssh` and the
        /// daemon's transfer `ssh` can want the same host at the same moment,
        /// and asking a person twice for one password — two dialogs, one of
        /// which stays on screen after the other is answered — is not a thing
        /// to make somebody do.
        replies: Vec<Reply>,
    },
    /// The vault's master password. Carries everything that is waiting for
    /// the vault to open: passwords to be written into it, and hosts to be
    /// answered out of it.
    Vault {
        purpose: Purpose,
        attempts: u32,
        saves: Vec<(String, String)>,
        lookups: Vec<Lookup>,
    },
}

/// A question the caller has to put in front of the human, with the arguments
/// of the `SecretNeeded` signal it should emit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub id: u64,
    pub tag: String,
    pub prompt: String,
}

/// What answering or refusing a question led to.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// No such question. A stale id, or a malicious one.
    Unknown,
    Done,
    /// The connection already received its answer. Report a storage problem
    /// to the window without dropping questions for other waiting connections.
    StorageFailed {
        reason: &'static str,
        questions: Vec<Question>,
    },
    /// Answered, and it raised more questions — a wrong master password asks
    /// again; a refused unlock asks the hosts that were waiting on it for
    /// their own passwords. The caller emits one signal per entry.
    Then(Vec<Question>),
}

impl Outcome {
    fn vault_write_failed(questions: Vec<Question>) -> Self {
        Self::StorageFailed {
            reason: "Owlery could not save one or more credentials in the vault. \
                     They are still in memory. Check available space and file permissions \
                     before choosing Remember again.",
            questions,
        }
    }

    /// Whether there was a question to act on.
    #[must_use]
    pub const fn found(&self) -> bool {
        !matches!(self, Outcome::Unknown)
    }
}

/// Where a remembered password goes.
enum Policy {
    /// Read `Settings::current()` at the moment it matters.
    Settings,
    /// Fixed, for tests. `None` is "nowhere".
    Fixed(Option<PasswordStore>),
}

/// The secrets a running Owlery knows, and the questions it is waiting on.
#[derive(Clone)]
pub struct Secrets {
    inner: Arc<Mutex<Inner>>,
    /// Whether to consult and write the OS keyring.
    ///
    /// Off in unit tests: they run against the developer's real keyring
    /// otherwise, which is both slow and rude. The keyring itself is covered by
    /// its own tests, which clean up after themselves.
    keyring: bool,
    policy: Arc<Policy>,
    /// How expensive a *new* vault's key derivation is. Standard outside tests.
    cost: vault::Cost,
}

impl Default for Secrets {
    fn default() -> Self {
        Secrets::new()
    }
}

struct Inner {
    /// Answers, keyed by host. Held only in memory — see the module docs.
    cache: HashMap<String, String>,
    pending: HashMap<u64, Pending>,
    /// Which host question is already outstanding for a host.
    asking: HashMap<String, u64>,
    /// How many answers have been handed to an asker, per host. Read by the
    /// engine around a connection attempt, so that a failure asks again for a
    /// secret only when one was actually used ([`Secrets::served`]).
    served: HashMap<String, u64>,
    /// Retry these slots with a fresh prompt. Leave any durable copy alone.
    retry: HashSet<String>,
    /// The vault question on screen, if one is. At most one at a time, for the
    /// same reason a host has at most one: two master-password dialogs for one
    /// vault is worse than the feature not existing.
    vault_question: Option<u64>,
    vault: Vault,
    next_id: u64,
}

impl Inner {
    fn at(vault: Vault) -> Inner {
        Inner {
            cache: HashMap::new(),
            pending: HashMap::new(),
            asking: HashMap::new(),
            served: HashMap::new(),
            retry: HashSet::new(),
            vault_question: None,
            vault,
            next_id: 0,
        }
    }

    fn fresh_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Register a host question, or join the one already on screen.
    fn host_question(&mut self, tag: &str, prompt: &str, replies: Vec<Reply>) -> (u64, bool) {
        if let Some(&id) = self.asking.get(tag) {
            if let Some(Pending::Host { replies: there, .. }) = self.pending.get_mut(&id) {
                there.extend(replies);
                return (id, false);
            }
            // A stale index entry: the question is gone. Fall through and ask.
            self.asking.remove(tag);
        }
        let id = self.fresh_id();
        self.pending.insert(
            id,
            Pending::Host {
                tag: tag.to_owned(),
                prompt: prompt.to_owned(),
                cacheable: true,
                replies,
            },
        );
        self.asking.insert(tag.to_owned(), id);
        (id, true)
    }

    /// Register a question that is asked this once: never joined, never
    /// cached, never stored.
    fn once_question(&mut self, host: &str, prompt: &str, replies: Vec<Reply>) -> u64 {
        let id = self.fresh_id();
        self.pending.insert(
            id,
            Pending::Host {
                // Not a slot anything else can be under, so the `asking`
                // bookkeeping for the host's real slots is never disturbed.
                tag: format!("{host}{SLOT_SEP}once {id}"),
                prompt: prompt.to_owned(),
                cacheable: false,
                replies,
            },
        );
        id
    }

    fn count_served(&mut self, slot: &str) {
        *self.served.entry(host_of(slot).to_owned()).or_default() += 1;
    }

    /// Register a vault question, or fold `saves` and `lookups` into the one
    /// already on screen. Returns the question to emit, if it is new.
    fn vault_question(
        &mut self,
        purpose: Purpose,
        attempts: u32,
        saves: Vec<(String, String)>,
        lookups: Vec<Lookup>,
    ) -> (u64, Option<Question>) {
        if let Some(id) = self.vault_question {
            if let Some(Pending::Vault {
                saves: s,
                lookups: l,
                ..
            }) = self.pending.get_mut(&id)
            {
                s.extend(saves);
                l.extend(lookups);
                return (id, None);
            }
            self.vault_question = None;
        }
        let id = self.fresh_id();
        self.pending.insert(
            id,
            Pending::Vault {
                purpose,
                attempts,
                saves,
                lookups,
            },
        );
        self.vault_question = Some(id);
        let prompt = purpose.prompt(attempts);
        (
            id,
            Some(Question {
                id,
                tag: vault::TAG.to_owned(),
                prompt: prompt.to_owned(),
            }),
        )
    }

    /// The vault will not be opened. Everyone who was waiting on it for a
    /// host's password gets asked for that password directly — in ssh's
    /// words, as if the vault had never been involved — and anything waiting
    /// to be written stays in memory only.
    fn give_up_on_vault(
        &mut self,
        saves: Vec<(String, String)>,
        lookups: Vec<Lookup>,
    ) -> Vec<Question> {
        if !saves.is_empty() {
            tracing::info!(
                hosts = saves.len(),
                "the vault was not opened; keeping these passwords for this session only"
            );
        }
        let mut questions = Vec::new();
        for lookup in lookups {
            // Answered while the vault dialog was up, by another route.
            if let Some(known) = self.cache.get(&lookup.tag).cloned() {
                for reply in lookup.replies {
                    let _ = reply.send(Some(known.clone()));
                }
                continue;
            }
            let (id, new) = self.host_question(&lookup.tag, &lookup.prompt, lookup.replies);
            if new {
                questions.push(Question {
                    id,
                    tag: host_of(&lookup.tag).to_owned(),
                    prompt: lookup.prompt,
                });
            }
        }
        questions
    }

    /// The vault is open: write what was waiting and answer who was waiting.
    fn drain_vault(
        &mut self,
        saves: Vec<(String, String)>,
        lookups: Vec<Lookup>,
    ) -> (Vec<Question>, bool) {
        let mut write_failed = false;
        for (tag, secret) in saves {
            match self.vault.put(&tag, &secret) {
                Ok(()) => tracing::info!(tag, "saved to the vault"),
                Err(e) => {
                    tracing::warn!(tag, "could not save to the vault: {e}");
                    write_failed = true;
                }
            }
        }
        let mut unanswered = Vec::new();
        for lookup in lookups {
            match self.vault.get(&lookup.tag) {
                Some(secret) => {
                    self.cache.insert(lookup.tag.clone(), secret.clone());
                    for reply in lookup.replies {
                        let _ = reply.send(Some(secret.clone()));
                    }
                }
                // Held, but unreadable — an altered entry. The human is the
                // only remaining source.
                None => unanswered.push(lookup),
            }
        }
        (self.give_up_on_vault(Vec::new(), unanswered), write_failed)
    }

    fn vault_failed(
        &mut self,
        purpose: Purpose,
        saves: Vec<(String, String)>,
        lookups: Vec<Lookup>,
    ) -> Outcome {
        let saving = !saves.is_empty();
        let questions = self.give_up_on_vault(saves, lookups);
        match purpose {
            Purpose::UnlockForRekey | Purpose::Rekey => Outcome::StorageFailed {
                reason: "The master password was not changed. Check that you can open \
                         the vault with your current password, then try again in Settings.",
                questions,
            },
            Purpose::Unlock if !saving => finished(questions),
            Purpose::Unlock => Outcome::StorageFailed {
                reason: "The vault did not open. New credentials are in memory only. \
                         Check the master password before choosing Remember again.",
                questions,
            },
            Purpose::Create => Outcome::vault_write_failed(questions),
        }
    }
}

/// What [`Secrets::ask`] decided to do.
pub enum Ask {
    /// Answered from what we already know; nobody was asked.
    Cached(String),
    /// Somebody has to be asked. The caller emits the signal and awaits.
    Ask {
        id: u64,
        waiter: oneshot::Receiver<Option<String>>,
    },
    /// This host is already being asked about — or the vault that holds it is
    /// already being unlocked. Wait for that answer; do **not** put a second
    /// prompt on screen.
    Joined {
        id: u64,
        waiter: oneshot::Receiver<Option<String>>,
    },
    /// The vault holds this host's password and is locked. The caller emits
    /// `question` — the master-password prompt, not the host's — and awaits
    /// `waiter`, which is answered out of the vault once it opens, or by the
    /// human directly if it never does.
    Unlock {
        question: Question,
        waiter: oneshot::Receiver<Option<String>>,
    },
}

impl Ask {
    /// Which arm this is, for test failure messages. `Ask` carries a channel, so
    /// it cannot derive `Debug` usefully.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Ask::Cached(_) => "cached",
            Ask::Ask { .. } => "ask",
            Ask::Joined { .. } => "joined",
            Ask::Unlock { .. } => "unlock",
        }
    }
}

impl Secrets {
    /// The real thing: keyring on, vault in the state directory, the store
    /// chosen by the settings file.
    #[must_use]
    pub fn new() -> Secrets {
        let vault = match Vault::default_path() {
            Some(path) => Vault::at(path),
            None => {
                tracing::warn!("no state directory, so no vault can exist");
                Vault::at("/nonexistent/owlery/vault.json")
            }
        };
        Secrets {
            inner: Arc::new(Mutex::new(Inner::at(vault))),
            keyring: true,
            policy: Arc::new(Policy::Settings),
            cost: vault::Cost::standard(),
        }
    }

    /// A store that never touches the OS keyring and never stores anything.
    /// For tests.
    #[must_use]
    pub fn in_memory_only() -> Secrets {
        // A path nothing will ever write, because the policy stores nowhere.
        Secrets::with_vault(
            Vault::at(std::env::temp_dir().join("owlery-never-written/vault.json")),
            None,
        )
    }

    /// A store with a vault at a path of the caller's choosing and a fixed
    /// storage policy, keyring off. For tests of the vault's state machine.
    #[must_use]
    pub fn with_vault(vault: Vault, store: Option<PasswordStore>) -> Secrets {
        Secrets {
            inner: Arc::new(Mutex::new(Inner::at(vault))),
            keyring: false,
            policy: Arc::new(Policy::Fixed(store)),
            cost: vault::Cost::cheap(),
        }
    }

    /// Where a remembered password goes right now, or `None` for nowhere.
    ///
    /// Read at the moment it matters rather than held from startup, because
    /// someone turning saving off has just decided something about the
    /// password they are typing.
    fn store(&self) -> Option<PasswordStore> {
        match &*self.policy {
            Policy::Fixed(store) => *store,
            Policy::Settings => {
                let s = owlery_settings::Settings::current();
                s.save_passwords.then_some(s.password_store)
            }
        }
    }

    /// Answer for `tag` if it is already known, or register a question.
    ///
    /// `prompt` is ssh's own line, kept with the question so that a host whose
    /// answer was expected from the vault can still be asked in ssh's words if
    /// the vault is never opened.
    ///
    /// Split from the waiting so the caller can emit its D-Bus signal *after*
    /// the pending entry exists — a signal that arrives before the request is
    /// registered would be answered into nothing.
    pub async fn ask(&self, tag: &str, prompt: &str) -> Ask {
        self.pending_ids().await;
        let Some(slot) = slot(tag, prompt) else {
            let mut inner = self.inner.lock().await;
            let (reply, waiter) = oneshot::channel();
            let id = inner.once_question(tag, prompt, vec![reply]);
            return Ask::Ask { id, waiter };
        };
        let tag = slot.as_str();
        {
            let mut inner = self.inner.lock().await;
            if inner.retry.contains(tag) {
                return Self::prompt(&mut inner, tag, prompt);
            }
            if let Some(known) = inner.cache.get(tag).cloned() {
                inner.count_served(tag);
                return Ask::Cached(known);
            }
        }

        // The keyring, outside the lock. Unlocking one can put the desktop's own
        // passphrase dialog on screen and wait for a person, and holding the
        // mutex across that would stall every other host behind it. Consulted
        // whatever the store setting says: a password saved there last month
        // is still the user's password.
        if self.keyring {
            if let Some(stored) = crate::keyring::lookup(tag).await {
                let mut inner = self.inner.lock().await;
                // Into the memory cache too, so the next ssh for this host does
                // not go back to the keyring — and does not risk a second
                // unlock prompt.
                if inner.retry.contains(tag) {
                    return Self::prompt(&mut inner, tag, prompt);
                }
                inner.cache.insert(tag.to_owned(), stored.clone());
                inner.count_served(tag);
                return Ask::Cached(stored);
            }
        }

        let mut inner = self.inner.lock().await;
        // Re-checked: another prompt for the same host may have been answered
        // while the keyring was being consulted.
        if let Some(known) = inner.cache.get(tag).cloned() {
            inner.count_served(tag);
            return Ask::Cached(known);
        }

        // The vault — only if it actually holds this host. A master-password
        // prompt on behalf of a host that would gain nothing from it is a
        // dialog the user cannot make sense of.
        if inner.vault.holds(tag) {
            if let Some(secret) = inner.vault.get(tag) {
                inner.cache.insert(tag.to_owned(), secret.clone());
                inner.count_served(tag);
                return Ask::Cached(secret);
            }
            if !inner.vault.is_unlocked() {
                let (reply, waiter) = oneshot::channel();
                let lookup = Lookup {
                    tag: tag.to_owned(),
                    prompt: prompt.to_owned(),
                    replies: vec![reply],
                };
                let (id, question) =
                    inner.vault_question(Purpose::Unlock, 0, Vec::new(), vec![lookup]);
                return match question {
                    Some(question) => Ask::Unlock { question, waiter },
                    None => Ask::Joined { id, waiter },
                };
            }
            // Open, held, and unreadable: an altered entry. Fall through to
            // the human, who is the only remaining source.
        }

        Self::prompt(&mut inner, tag, prompt)
    }

    fn prompt(inner: &mut Inner, tag: &str, prompt: &str) -> Ask {
        let (reply, waiter) = oneshot::channel();
        let (id, new) = inner.host_question(tag, prompt, vec![reply]);
        if new {
            Ask::Ask { id, waiter }
        } else {
            Ask::Joined { id, waiter }
        }
    }

    /// Retire prompts whose last caller stopped waiting. Other callers for the
    /// same host keep their shared prompt; a cancelled transfer cannot cancel
    /// a browsing session's question.
    pub async fn pending_ids(&self) -> Vec<u64> {
        let mut inner = self.inner.lock().await;
        inner.prune_abandoned();
        inner.pending.keys().copied().collect()
    }

    /// Only the questions, never answers or the internal cache keys.
    /// A window may open after a job started waiting, or miss a signal
    /// between session-bus registration and its subscription.
    pub(crate) async fn pending_questions(&self) -> Vec<Question> {
        let mut inner = self.inner.lock().await;
        inner.prune_abandoned();
        let mut questions = inner
            .pending
            .iter()
            .map(|(&id, pending)| {
                let (tag, prompt) = match pending {
                    Pending::Host { tag, prompt, .. } => (host_of(tag), prompt.as_str()),
                    Pending::Vault {
                        purpose, attempts, ..
                    } => (vault::TAG, purpose.prompt(*attempts)),
                };
                Question {
                    id,
                    tag: tag.to_owned(),
                    prompt: prompt.to_owned(),
                }
            })
            .collect::<Vec<_>>();
        questions.sort_unstable_by_key(|q| q.id);
        questions
    }

    /// Wait for an answer to `id`, giving up after [`ANSWER_TIMEOUT`].
    ///
    /// A timeout drops the pending entry, so a late answer is discarded rather
    /// than cached for a question nobody remembers asking.
    pub async fn wait(&self, id: u64, waiter: oneshot::Receiver<Option<String>>) -> Option<String> {
        match tokio::time::timeout(ANSWER_TIMEOUT, waiter).await {
            Ok(Ok(answer)) => answer,
            // Cancelled, or nobody was listening.
            Ok(Err(_)) => None,
            Err(_) => {
                let mut inner = self.inner.lock().await;
                inner.drop_question(id);
                None
            }
        }
    }

    /// Answer a question.
    ///
    /// For a host: the answer is cached under the host the question was about,
    /// so the next `ssh` for the same host — and the daemon starts one per
    /// transfer — does not ask again. That caching is the difference between
    /// this being usable and being a dialog that appears on every file.
    ///
    /// For the vault: `secret` is the master password, `remember` is ignored,
    /// and what follows depends on whether it opened.
    pub async fn provide(&self, id: u64, secret: String, remember: bool) -> Outcome {
        let taken = {
            let mut inner = self.inner.lock().await;
            inner.prune_abandoned();
            let Some(pending) = inner.pending.remove(&id) else {
                return Outcome::Unknown;
            };
            match pending {
                Pending::Host {
                    tag,
                    cacheable,
                    replies,
                    ..
                } => {
                    if cacheable {
                        inner.asking.remove(&tag);
                    }
                    // A caller can disappear even after pruning. Only an
                    // answer delivered to a live waiter may enter the cache or
                    // durable store; a late GUI response must not revive a
                    // cancelled question before the next Pending poll.
                    let mut delivered = false;
                    for reply in replies {
                        delivered |= reply.send(Some(secret.clone())).is_ok();
                    }
                    if !delivered {
                        return Outcome::Unknown;
                    }
                    inner.count_served(&tag);
                    if !cacheable {
                        // Answered, and that is all: see [`slot`].
                        return Outcome::Done;
                    }
                    inner.retry.remove(&tag);
                    inner.cache.insert(tag.clone(), secret.clone());
                    Err(tag)
                }
                Pending::Vault {
                    purpose,
                    attempts,
                    saves,
                    lookups,
                } => {
                    inner.vault_question = None;
                    Ok((purpose, attempts, saves, lookups))
                }
            }
        };

        match taken {
            Err(tag) => {
                if remember {
                    self.remember(&tag, &secret).await
                } else {
                    Outcome::Done
                }
            }
            Ok((purpose, attempts, saves, lookups)) => {
                self.open_vault(purpose, attempts, secret, saves, lookups)
                    .await
            }
        }
    }

    /// Only now, and only if asked, and only where the user said. Storing is
    /// never a side effect of answering — see the module docs.
    async fn remember(&self, tag: &str, secret: &str) -> Outcome {
        match self.store() {
            None => {
                // The session still has the secret; only the convenience is
                // given up, which is the trade the person who turned this off
                // is making on purpose.
                tracing::info!(tag, "not saving the password: turned off in settings");
                Outcome::Done
            }
            Some(PasswordStore::Keyring) => {
                if !self.keyring {
                    return Outcome::Done;
                }
                // Not a failure of the connection: the session has the secret,
                // and only the convenience was lost.
                match crate::keyring::store(tag, secret).await {
                    Ok(()) => tracing::info!(tag, "saved to the keyring"),
                    Err(e) => {
                        tracing::warn!(tag, "could not save to the keyring: {e}");
                        return Outcome::StorageFailed {
                            reason: "Your desktop keyring could not save this credential. \
                                     The transfer service still has it in memory. Unlock your \
                                     keyring or choose Owlery’s vault in Settings before \
                                     asking to save it again.",
                            questions: Vec::new(),
                        };
                    }
                }
                Outcome::Done
            }
            Some(PasswordStore::Vault) => {
                let mut inner = self.inner.lock().await;
                if inner.vault.is_unlocked() {
                    match inner.vault.put(tag, secret) {
                        Ok(()) => tracing::info!(tag, "saved to the vault"),
                        Err(e) => {
                            tracing::warn!(tag, "could not save to the vault: {e}");
                            return Outcome::vault_write_failed(Vec::new());
                        }
                    }
                    return Outcome::Done;
                }
                let purpose = if inner.vault.exists() {
                    Purpose::Unlock
                } else {
                    Purpose::Create
                };
                let (_, question) = inner.vault_question(
                    purpose,
                    0,
                    vec![(tag.to_owned(), secret.to_owned())],
                    Vec::new(),
                );
                match question {
                    Some(q) => Outcome::Then(vec![q]),
                    None => Outcome::Done,
                }
            }
        }
    }

    /// The human has typed a master password. Derive, then create or unlock.
    async fn open_vault(
        &self,
        purpose: Purpose,
        attempts: u32,
        master: String,
        saves: Vec<(String, String)>,
        lookups: Vec<Lookup>,
    ) -> Outcome {
        // The derivation is the slow part, and it runs outside the lock and off
        // the async threads: a memory-hard KDF blocking a tokio worker for most
        // of a second stalls every transfer's progress reporting with it.
        let kdf = match purpose {
            Purpose::Create | Purpose::Rekey => Some(vault::Kdf::fresh(self.cost)),
            Purpose::Unlock | Purpose::UnlockForRekey => self.inner.lock().await.vault.challenge(),
        };
        let derived = match kdf {
            Some(kdf) => {
                // Wiped once the key is derived: the master password unlocks
                // every entry, and a freed `String` leaves it in a heap page.
                let master = zeroize::Zeroizing::new(master);
                let job = tokio::task::spawn_blocking(move || {
                    vault::derive(&master, &kdf).map(|key| (kdf, key))
                });
                match job.await {
                    Ok(Ok(pair)) => Some(pair),
                    Ok(Err(e)) => {
                        tracing::warn!("could not derive the vault key: {e}");
                        None
                    }
                    Err(_) => None,
                }
            }
            None => None,
        };

        let mut inner = self.inner.lock().await;
        let Some((kdf, key)) = derived else {
            return inner.vault_failed(purpose, saves, lookups);
        };
        let opened = match purpose {
            Purpose::Create => inner.vault.create_with(kdf, key),
            Purpose::Unlock | Purpose::UnlockForRekey => inner.vault.unlock_with(key),
            Purpose::Rekey => inner.vault.rekey(kdf, key).map(|_| ()),
        };
        match opened {
            Ok(()) => {
                let (mut questions, write_failed) = inner.drain_vault(saves, lookups);
                if purpose == Purpose::UnlockForRekey {
                    // Open now; the question the user actually asked comes next.
                    let (_, next) = inner.vault_question(Purpose::Rekey, 0, Vec::new(), Vec::new());
                    questions.extend(next);
                }
                if write_failed {
                    Outcome::vault_write_failed(questions)
                } else {
                    finished(questions)
                }
            }
            Err(vault::Error::Wrong) if attempts + 1 < MASTER_ATTEMPTS => {
                tracing::info!(
                    attempt = attempts + 1,
                    "wrong master password; asking again"
                );
                let (_, question) = inner.vault_question(purpose, attempts + 1, saves, lookups);
                finished(question.into_iter().collect())
            }
            Err(e) => {
                tracing::warn!(?purpose, "the vault did not do it: {e}");
                inner.vault_failed(purpose, saves, lookups)
            }
        }
    }

    /// Refuse a question.
    ///
    /// For a host: the asker gets nothing and `ssh` fails, which is the correct
    /// outcome for "I do not want to type this". For the vault: nothing is
    /// stored, and the hosts that were waiting on it are asked directly.
    pub async fn cancel(&self, id: u64) -> Outcome {
        let mut inner = self.inner.lock().await;
        match inner.pending.remove(&id) {
            Some(Pending::Host {
                tag,
                cacheable,
                replies,
                ..
            }) => {
                if cacheable {
                    inner.asking.remove(&tag);
                }
                for reply in replies {
                    let _ = reply.send(None);
                }
                Outcome::Done
            }
            Some(Pending::Vault { saves, lookups, .. }) => {
                inner.vault_question = None;
                finished(inner.give_up_on_vault(saves, lookups))
            }
            None => Outcome::Unknown,
        }
    }

    /// A connection failure may mean a password was rejected, or the server
    /// simply went away. Prompt again without destroying a keyring or vault
    /// entry. Only an explicit save may replace it.
    pub async fn retry_after(&self, host: &str, before: u64) -> bool {
        let mut inner = self.inner.lock().await;
        if inner.served.get(host).copied().unwrap_or(0) == before {
            return false;
        }
        let Inner { cache, retry, .. } = &mut *inner;
        let was = cache.len();
        cache.retain(|name, _| {
            if host_of(name) == host {
                retry.insert(name.clone());
                false
            } else {
                true
            }
        });
        cache.len() != was
    }

    /// Explicitly remove a host's password and any key passphrases used
    /// in this session, including those waiting for a retry.
    pub async fn forget(&self, tag: &str) -> bool {
        let family = |name: &str| host_of(name) == tag;
        let (slots, from_memory, from_vault) = {
            let mut inner = self.inner.lock().await;
            let mut slots: Vec<String> = inner
                .cache
                .keys()
                .chain(inner.retry.iter())
                .chain(inner.vault.tags().iter())
                .filter(|name| family(name))
                .cloned()
                .collect();
            if !slots.iter().any(|name| name == tag) {
                slots.push(tag.to_owned());
            }
            slots.sort();
            slots.dedup();
            let mut from_memory = false;
            let mut from_vault = false;
            for name in &slots {
                inner.retry.remove(name);
                from_memory |= inner.cache.remove(name).is_some();
                // The vault too, or "forget" would be a lie that lasts until
                // the next launch. Needs no key, by design.
                from_vault |= inner.vault.forget(name);
            }
            (slots, from_memory, from_vault)
        };
        // The keyring too, for the same reason — and a *wrong* stored password
        // would be retried for ever with no way for the user to get a prompt
        // back.
        let mut from_keyring = false;
        if self.keyring {
            for name in &slots {
                from_keyring |= crate::keyring::forget(name).await;
            }
        }
        from_memory || from_vault || from_keyring
    }

    /// How many answers have been handed out for `host` so far, from the cache,
    /// a store or a person.
    ///
    /// The engine reads it before and after a connection attempt. A failure
    /// with no answer handed out in between (the host was down, the name did
    /// not resolve) is not evidence against a stored password, and forgetting
    /// it then deleted, for good, a password the user may not have anywhere
    /// else.
    pub async fn served(&self, host: &str) -> u64 {
        self.inner
            .lock()
            .await
            .served
            .get(host)
            .copied()
            .unwrap_or(0)
    }

    /// How many hosts we hold a secret for. For tests and diagnostics; never the
    /// secrets themselves.
    pub async fn known_hosts(&self) -> usize {
        self.inner.lock().await.cache.len()
    }

    /// Whether the vault is open right now. For tests and diagnostics.
    pub async fn vault_unlocked(&self) -> bool {
        self.inner.lock().await.vault.is_unlocked()
    }

    /// Whether there is a vault, how many passwords it holds, and whether it
    /// is open — what a settings screen needs to offer the right buttons.
    pub async fn vault_status(&self) -> (bool, usize, bool) {
        let inner = self.inner.lock().await;
        (
            inner.vault.exists(),
            inner.vault.len(),
            inner.vault.is_unlocked(),
        )
    }

    /// Start changing the master password: the questions to put on screen.
    ///
    /// Locked, the first question is the unlock — a rekey needs the key in
    /// hand, and that is also what makes it proof of the old password rather
    /// than a check of it. Open, the only question is the new password.
    /// Refused, in words, when there is no vault or when a vault prompt is
    /// already on screen: joining a pending question would let its answer
    /// finish without the rekey that was asked for.
    pub async fn change_master(&self) -> Result<Outcome, &'static str> {
        let mut inner = self.inner.lock().await;
        if !inner.vault.exists() {
            return Err("there is no vault to change the password of");
        }
        if inner.vault_question.is_some() {
            return Err("answer the vault prompt already on screen first");
        }
        let purpose = if inner.vault.is_unlocked() {
            Purpose::Rekey
        } else {
            Purpose::UnlockForRekey
        };
        let (_, question) = inner.vault_question(purpose, 0, Vec::new(), Vec::new());
        Ok(finished(question.into_iter().collect()))
    }

    /// Remove the vault and every password in it; how many went.
    ///
    /// No master password needed — deleting the file never did — and the
    /// session's own answers stay in memory, so nothing connected drops.
    pub async fn remove_vault(&self) -> Result<usize, String> {
        let mut inner = self.inner.lock().await;
        if inner.vault_question.is_some() {
            return Err("answer the vault prompt already on screen first".to_owned());
        }
        inner.vault.dissolve().map_err(|e| e.to_string())
    }
}

impl Inner {
    /// A question timed out. Whatever was waiting on it is dropped; the
    /// receivers see a closed channel and answer `None` for themselves.
    fn prune_abandoned(&mut self) {
        let mut abandoned = Vec::new();
        for (id, pending) in &mut self.pending {
            let empty = match pending {
                Pending::Host { replies, .. } => {
                    replies.retain(|reply| !reply.is_closed());
                    replies.is_empty()
                }
                Pending::Vault {
                    purpose: Purpose::Unlock,
                    saves,
                    lookups,
                    ..
                } => {
                    for lookup in lookups.iter_mut() {
                        lookup.replies.retain(|reply| !reply.is_closed());
                    }
                    lookups.retain(|lookup| !lookup.replies.is_empty());
                    saves.is_empty() && lookups.is_empty()
                }
                _ => false, // Explicit create/rekey prompts belong to the user.
            };
            if empty {
                abandoned.push(*id);
            }
        }
        for id in abandoned {
            self.drop_question(id);
        }
    }

    fn drop_question(&mut self, id: u64) {
        match self.pending.remove(&id) {
            Some(Pending::Host { tag, cacheable, .. }) => {
                if cacheable {
                    self.asking.remove(&tag);
                }
            }
            Some(Pending::Vault { .. }) => {
                self.vault_question = None;
            }
            None => {}
        }
    }
}

fn finished(questions: Vec<Question>) -> Outcome {
    if questions.is_empty() {
        Outcome::Done
    } else {
        Outcome::Then(questions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Answer fixtures keep their receiver alive: dropping it models a
    // cancelled caller, whose late answer must no longer seed the cache.

    #[tokio::test]
    async fn a_late_window_can_answer_every_live_prompt_once() {
        let secrets = Secrets::in_memory_only();
        let key = "Enter passphrase for key '/home/u/test':";
        let Ask::Ask { id, waiter } = secrets.ask("server", key).await else {
            panic!()
        };
        let Ask::Joined { waiter: joined, .. } = secrets.ask("server", key).await else {
            panic!()
        };
        let Ask::Ask {
            id: once,
            waiter: otp,
        } = secrets.ask("server", "OTP:").await
        else {
            panic!()
        };
        assert_eq!(
            secrets.pending_questions().await,
            vec![
                Question {
                    id,
                    tag: "server".into(),
                    prompt: key.into()
                },
                Question {
                    id: once,
                    tag: "server".into(),
                    prompt: "OTP:".into()
                },
            ]
        );
        drop(otp);
        drop(waiter);
        assert_eq!(secrets.pending_questions().await.len(), 1);
        assert_eq!(
            secrets.provide(id, "answer".into(), false).await,
            Outcome::Done
        );
        assert_eq!(joined.await.unwrap().as_deref(), Some("answer"));
        assert!(secrets.pending_questions().await.is_empty());
    }

    #[tokio::test]
    async fn cancelled_waiters_do_not_leave_or_cancel_someone_elses_prompt() {
        let secrets = Secrets::in_memory_only();
        let Ask::Ask { id, waiter } = secrets.ask("shared", "password:").await else {
            panic!()
        };
        let Ask::Joined { waiter: other, .. } = secrets.ask("shared", "password:").await else {
            panic!()
        };
        drop(waiter);
        assert_eq!(secrets.pending_ids().await, vec![id]);
        drop(other);
        assert!(secrets.pending_ids().await.is_empty());
        assert!(!secrets
            .provide(id, "late answer".into(), false)
            .await
            .found());
        let Ask::Ask {
            id: next,
            waiter: _next_waiter,
        } = secrets.ask("shared", "password:").await
        else {
            panic!()
        };
        assert_ne!(id, next);
    }

    #[tokio::test]
    async fn late_answer_is_ignored_without_an_intervening_pending_poll() {
        let secrets = Secrets::in_memory_only();
        let Ask::Ask { id, waiter } = secrets.ask("cancelled", "password").await else {
            panic!()
        };
        drop(waiter);
        assert!(!secrets
            .provide(id, "late secret".into(), true)
            .await
            .found());
        assert_eq!(secrets.known_hosts().await, 0);
        let Ask::Ask {
            id: next,
            waiter: _waiter,
        } = secrets.ask("cancelled", "password").await
        else {
            panic!("late answer was cached")
        };
        assert_ne!(id, next);
    }

    #[tokio::test]
    async fn one_cancelled_waiter_does_not_discard_a_shared_answer() {
        let secrets = Secrets::in_memory_only();
        let Ask::Ask { id, waiter } = secrets.ask("shared", "password").await else {
            panic!()
        };
        let Ask::Joined { waiter: other, .. } = secrets.ask("shared", "password").await else {
            panic!()
        };
        drop(waiter);
        assert!(secrets
            .provide(id, "shared secret".into(), false)
            .await
            .found());
        assert_eq!(other.await.unwrap().as_deref(), Some("shared secret"));
        assert_eq!(secrets.known_hosts().await, 1);
    }
    const PW: &str = "password:";

    #[tokio::test]
    async fn an_answer_is_reused_for_the_same_host() {
        // The difference between usable and a dialog on every file: the daemon
        // starts one ssh per transfer, so without caching a ten-file queue asks
        // ten times.
        let s = Secrets::in_memory_only();
        let Ask::Ask { id, waiter } = s.ask("prod", PW).await else {
            panic!("nothing is known yet, so it must ask");
        };
        assert!(s.provide(id, "hunter2".into(), false).await.found());
        assert_eq!(s.wait(id, waiter).await.as_deref(), Some("hunter2"));

        match s.ask("prod", PW).await {
            Ask::Cached(known) => assert_eq!(known, "hunter2"),
            other => panic!("it should not ask again for one host: {:?}", other.name()),
        }
    }

    #[tokio::test]
    async fn a_second_ask_for_one_host_joins_the_prompt_already_on_screen() {
        // The window's browsing ssh and the daemon's transfer ssh can want the
        // same host at the same moment. Two dialogs for one password — one of
        // which stays up after the other is answered — is not a thing to make
        // somebody do.
        let s = Secrets::in_memory_only();
        let Ask::Ask { id, waiter } = s.ask("prod", PW).await else {
            panic!("the first ask should raise a prompt")
        };
        let Ask::Joined {
            id: joined,
            waiter: second,
        } = s.ask("prod", PW).await
        else {
            panic!("the second should join it, not raise another")
        };
        assert_eq!(joined, id, "one question, one id");

        assert_eq!(s.provide(id, "hunter2".into(), false).await, Outcome::Done);
        // Both askers get the answer.
        assert_eq!(s.wait(id, waiter).await.as_deref(), Some("hunter2"));
        assert_eq!(s.wait(id, second).await.as_deref(), Some("hunter2"));
    }

    #[tokio::test]
    async fn a_refused_prompt_refuses_everyone_waiting_on_it() {
        let s = Secrets::in_memory_only();
        let Ask::Ask { id, waiter } = s.ask("prod", PW).await else {
            panic!("must ask")
        };
        let Ask::Joined { waiter: second, .. } = s.ask("prod", PW).await else {
            panic!("must join")
        };
        assert_eq!(s.cancel(id).await, Outcome::Done);
        assert_eq!(s.wait(id, waiter).await, None);
        assert_eq!(s.wait(id, second).await, None);
        // ...and the host is askable again, rather than stuck behind a dead
        // index entry.
        assert!(matches!(s.ask("prod", PW).await, Ask::Ask { .. }));
    }

    #[tokio::test]
    async fn hosts_do_not_share_a_secret() {
        let s = Secrets::in_memory_only();
        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("prod", PW).await
        else {
            panic!("must ask")
        };
        s.provide(id, "hunter2".into(), false).await;
        assert!(
            matches!(s.ask("staging", PW).await, Ask::Ask { .. }),
            "a password for one host says nothing about another"
        );
    }

    #[tokio::test]
    async fn refusing_gives_the_asker_nothing_and_caches_nothing() {
        // "I do not want to type this" must make ssh fail, not make it wait —
        // and must not be remembered as an answer.
        let s = Secrets::in_memory_only();
        let Ask::Ask { id, waiter } = s.ask("prod", PW).await else {
            panic!("must ask")
        };
        assert_eq!(s.cancel(id).await, Outcome::Done);
        assert_eq!(s.wait(id, waiter).await, None);
        assert_eq!(s.known_hosts().await, 0);
        assert!(matches!(s.ask("prod", PW).await, Ask::Ask { .. }));
    }

    #[tokio::test]
    async fn answering_a_question_nobody_asked_is_refused() {
        // Otherwise a stale or malicious id could seed the cache for a host the
        // user never saw a prompt for.
        let s = Secrets::in_memory_only();
        assert_eq!(s.provide(9999, "x".into(), false).await, Outcome::Unknown);
        assert_eq!(s.cancel(9999).await, Outcome::Unknown);
        assert_eq!(s.known_hosts().await, 0);
    }

    #[tokio::test]
    async fn a_question_cannot_be_answered_twice() {
        let s = Secrets::in_memory_only();
        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("prod", PW).await
        else {
            panic!("must ask")
        };
        assert_eq!(s.provide(id, "first".into(), false).await, Outcome::Done);
        assert_eq!(
            s.provide(id, "second".into(), false).await,
            Outcome::Unknown,
            "the second answer has no question"
        );
        match s.ask("prod", PW).await {
            Ask::Cached(known) => assert_eq!(known, "first"),
            other => panic!("still cached, got {}", other.name()),
        }
    }

    #[tokio::test]
    async fn forgetting_makes_the_next_attempt_ask_again() {
        // What an authentication failure has to do: a wrong password kept in
        // the cache is retried for ever, and the user is never asked why.
        let s = Secrets::in_memory_only();
        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("prod", PW).await
        else {
            panic!("must ask")
        };
        s.provide(id, "wrong".into(), false).await;
        assert!(s.forget("prod").await);
        assert!(!s.forget("prod").await, "already gone");
        assert!(matches!(s.ask("prod", PW).await, Ask::Ask { .. }));
    }

    const PASSPHRASE: &str = "Enter passphrase for key '/home/u/.ssh/id_ed25519': ";
    const PASSWORD: &str = "deploy@prod's password: ";

    /// Ask, answer with `secret`, and keep the asker alive until the answer
    /// has been delivered.
    async fn answer(s: &Secrets, prompt: &str, secret: &str) {
        let Ask::Ask { id, waiter } = s.ask("prod", prompt).await else {
            panic!("{prompt:?} must be asked")
        };
        assert_eq!(s.provide(id, secret.into(), false).await, Outcome::Done);
        assert_eq!(waiter.await.unwrap().as_deref(), Some(secret));
    }

    #[test]
    fn prompts_sort_into_the_secret_they_ask_for() {
        assert_eq!(slot("prod", PASSWORD).as_deref(), Some("prod"));
        assert_eq!(slot("prod", PW).as_deref(), Some("prod"));
        assert_eq!(
            slot("prod", "(deploy@prod) Password: ").as_deref(),
            Some("prod")
        );
        assert_eq!(
            slot("ftp://u@h", "Password for u at h").as_deref(),
            Some("ftp://u@h")
        );
        assert_eq!(
            slot("prod", PASSPHRASE).as_deref(),
            Some("prod\u{1f}key /home/u/.ssh/id_ed25519")
        );
        // A server's keyboard-interactive text, prefixed by ssh, pretending to
        // be about a key on this machine.
        assert_eq!(
            slot(
                "prod",
                "(deploy@prod) Enter passphrase for key '/home/u/.ssh/id_ed25519':"
            ),
            None
        );
        assert_eq!(slot("prod", "(deploy@prod) Verification code: "), None);
        assert_eq!(
            slot("dav", "WebDAV password for u at https://h").as_deref(),
            Some("dav")
        );
        assert_eq!(
            slot("s3", "S3 secret access key for k at https://h").as_deref(),
            Some("s3")
        );
        // Prompts that mention a password and are not asking for it. Each
        // used to be answered with the saved one (2026-12-09).
        for other in [
            "(deploy@prod) One-time password (OATH) for 'deploy': ",
            "New password: ",
            "Retype new password: ",
            "(current) UNIX password: ",
            "(deploy@prod) Your password has expired. Enter a new password: ",
        ] {
            assert_eq!(slot("prod", other), None, "{other:?}");
        }
        assert_eq!(
            slot("prod", "Are you sure you want to continue connecting?"),
            None
        );
    }

    #[tokio::test]
    async fn a_key_passphrase_is_never_the_answer_to_a_password_prompt() {
        // The leak this exists to stop: the passphrase was cached under the
        // host, and a server that declined the key and fell back to password
        // authentication received it from the cache, with no dialog shown.
        let s = Secrets::in_memory_only();
        answer(&s, PASSPHRASE, "key-passphrase").await;
        assert!(
            matches!(s.ask("prod", PASSWORD).await, Ask::Ask { .. }),
            "a password prompt is a new question"
        );
        // The passphrase is still there for the key that asked for it.
        assert!(matches!(
            s.ask("prod", PASSPHRASE).await,
            Ask::Cached(p) if p == "key-passphrase"
        ));
    }

    #[tokio::test]
    async fn a_prompt_that_is_not_ssh_s_own_is_asked_every_time() {
        // A one-time code, or a server's line made to look like a local key's.
        // Answered for the asker and kept nowhere, or a code would be reused
        // and a faked passphrase prompt would be answered from memory.
        let s = Secrets::in_memory_only();
        for prompt in [
            "(deploy@prod) Verification code: ",
            "(deploy@prod) Enter passphrase for key '/home/u/.ssh/id_ed25519':",
        ] {
            answer(&s, prompt, "123456").await;
            assert!(
                matches!(s.ask("prod", prompt).await, Ask::Ask { .. }),
                "{prompt}"
            );
        }
        assert_eq!(s.known_hosts().await, 0, "nothing was cached");
        assert!(
            matches!(s.ask("prod", PASSWORD).await, Ask::Ask { .. }),
            "and nothing answers the password"
        );
    }

    #[tokio::test]
    async fn two_different_prompts_for_one_host_are_two_questions() {
        // Joining them would hand the passphrase typed into one dialog to the
        // password prompt waiting behind it.
        let s = Secrets::in_memory_only();
        let Ask::Ask { id: first, .. } = s.ask("prod", PASSPHRASE).await else {
            panic!("must ask")
        };
        let Ask::Ask { id: second, .. } = s.ask("prod", PASSWORD).await else {
            panic!("a different secret, a different question")
        };
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn forgetting_a_host_forgets_its_key_passphrases_too() {
        // A wrong passphrase in the cache is retried for ever, like a wrong
        // password.
        let s = Secrets::in_memory_only();
        answer(&s, PASSPHRASE, "wrong").await;
        assert!(s.forget("prod").await);
        assert!(matches!(s.ask("prod", PASSPHRASE).await, Ask::Ask { .. }));
    }

    #[tokio::test]
    async fn every_answer_handed_out_is_counted_for_its_host() {
        let s = Secrets::in_memory_only();
        assert_eq!(s.served("prod").await, 0);
        answer(&s, PASSWORD, "pw").await;
        assert_eq!(s.served("prod").await, 1, "answered by a person");
        assert!(matches!(s.ask("prod", PASSWORD).await, Ask::Cached(_)));
        assert_eq!(s.served("prod").await, 2, "answered from memory");
        answer(&s, PASSPHRASE, "pp").await;
        assert_eq!(
            s.served("prod").await,
            3,
            "a key's slot counts for the host"
        );
        assert_eq!(s.served("other").await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_question_gives_up_rather_than_waiting_for_ever() {
        // The asker is a process nobody can see. An owlery-askpass waiting for
        // ever is an ssh waiting for ever is a queue that never moves.
        let s = Secrets::in_memory_only();
        let Ask::Ask { id, waiter } = s.ask("prod", PW).await else {
            panic!("must ask")
        };
        assert_eq!(s.wait(id, waiter).await, None);
        // ...and the question is gone, so a late answer is not cached for a
        // prompt nobody remembers.
        assert_eq!(s.provide(id, "late".into(), false).await, Outcome::Unknown);
        assert_eq!(s.known_hosts().await, 0);
    }

    // ---- the vault --------------------------------------------------------

    fn vault_secrets(dir: &tempfile::TempDir) -> Secrets {
        Secrets::with_vault(
            Vault::at(dir.path().join("vault.json")),
            Some(PasswordStore::Vault),
        )
    }

    #[tokio::test]
    async fn a_failed_connection_can_reprompt_without_erasing_a_saved_password() {
        let dir = tempfile::tempdir().unwrap();
        let s = vault_secrets(&dir);
        let Ask::Ask { id, waiter } = s.ask("prod", PW).await else {
            panic!()
        };
        let q = only(s.provide(id, "original".into(), true).await);
        assert!(s.provide(q.id, "master".into(), false).await.found());
        assert_eq!(s.wait(id, waiter).await.as_deref(), Some("original"));
        assert!(!s.retry_after("prod", s.served("prod").await).await);
        assert!(s.retry_after("prod", 0).await);
        assert!(Vault::at(dir.path().join("vault.json")).holds("prod"));
        let Ask::Ask { id, waiter } = s.ask("prod", PW).await else {
            panic!("must ask again")
        };
        assert!(s.provide(id, "corrected".into(), false).await.found());
        assert_eq!(s.wait(id, waiter).await.as_deref(), Some("corrected"));
        assert!(matches!(s.ask("prod", PW).await, Ask::Cached(value) if value == "corrected"));
        assert!(s.forget("prod").await);
        assert!(!Vault::at(dir.path().join("vault.json")).holds("prod"));
    }

    #[tokio::test]
    async fn an_abandoned_unlock_cannot_be_opened_by_a_late_answer() {
        let dir = tempfile::tempdir().unwrap();
        {
            let secrets = vault_secrets(&dir);
            let Ask::Ask {
                id,
                waiter: _waiting,
            } = secrets.ask("prod", PW).await
            else {
                panic!()
            };
            let create = only(secrets.provide(id, "host secret".into(), true).await);
            assert!(secrets
                .provide(create.id, "master secret".into(), false)
                .await
                .found());
        }
        let secrets = vault_secrets(&dir);
        let Ask::Unlock { question, waiter } = secrets.ask("prod", PW).await else {
            panic!()
        };
        drop(waiter);
        assert!(!secrets
            .provide(question.id, "master secret".into(), false)
            .await
            .found());
        assert!(!secrets.vault_unlocked().await);
        assert_eq!(secrets.known_hosts().await, 0);
    }

    /// The one question a vault raises, as the window would see it.
    fn only(outcome: Outcome) -> Question {
        match outcome {
            Outcome::Then(mut qs) if qs.len() == 1 => qs.remove(0),
            other => panic!("expected exactly one follow-up question, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_failed_vault_write_reports_it_without_losing_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = vault_secrets(&dir);
        let Ask::Ask { id, waiter } = secrets.ask("prod", PW).await else {
            panic!("must ask")
        };
        let create = only(secrets.provide(id, "session value".into(), true).await);
        assert_eq!(
            secrets.wait(id, waiter).await.as_deref(),
            Some("session value")
        );
        // The target becomes unwritable while the user chooses a master password.
        std::fs::create_dir(dir.path().join("vault.json")).unwrap();
        let result = secrets.provide(create.id, "master".into(), false).await;
        assert!(
            matches!(result, Outcome::StorageFailed { reason, questions }
            if reason.contains("vault") && !reason.contains("session value") && questions.is_empty())
        );
        assert!(matches!(secrets.ask("prod", PW).await, Ask::Cached(s) if s == "session value"));
    }

    #[tokio::test]
    async fn remembering_into_a_vault_that_does_not_exist_asks_to_create_one() {
        // The host's password is cached and its askers answered *before* the
        // master password is asked for: the connection must not wait on a
        // convenience.
        let dir = tempfile::tempdir().unwrap();
        let s = vault_secrets(&dir);
        let Ask::Ask { id, waiter } = s.ask("prod", PW).await else {
            panic!("must ask")
        };
        let q = only(s.provide(id, "hunter2".into(), true).await);
        assert_eq!(s.wait(id, waiter).await.as_deref(), Some("hunter2"));
        assert_eq!(q.tag, vault::TAG);
        assert_eq!(q.prompt, vault::PROMPT_CREATE);
        assert!(
            !dir.path().join("vault.json").exists(),
            "nothing written yet"
        );

        assert_eq!(
            s.provide(q.id, "correct horse".into(), false).await,
            Outcome::Done
        );
        assert!(s.vault_unlocked().await);
        // And it is really in the file: a fresh vault from disk holds it.
        let mut again = Vault::at(dir.path().join("vault.json"));
        assert!(again.holds("prod"));
        let key = vault::derive("correct horse", &again.challenge().unwrap()).unwrap();
        again.unlock_with(key).unwrap();
        assert_eq!(again.get("prod").as_deref(), Some("hunter2"));
    }

    #[tokio::test]
    async fn changing_the_master_password_of_an_open_vault_asks_once_and_reseals() {
        let dir = tempfile::tempdir().unwrap();
        let s = vault_secrets(&dir);
        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("prod", PW).await
        else {
            panic!("must ask")
        };
        let create = only(s.provide(id, "hunter2".into(), true).await);
        assert_eq!(
            s.provide(create.id, "correct horse".into(), false).await,
            Outcome::Done
        );
        assert!(s.vault_unlocked().await);

        let q = only(s.change_master().await.expect("a vault exists"));
        assert_eq!(
            (q.tag.as_str(), q.prompt.as_str()),
            (vault::TAG, vault::PROMPT_REKEY)
        );
        assert_eq!(
            s.provide(q.id, "battery staple".into(), false).await,
            Outcome::Done
        );
        assert!(s.vault_unlocked().await, "still open afterwards");

        let mut again = Vault::at(dir.path().join("vault.json"));
        let old = vault::derive("correct horse", &again.challenge().unwrap()).unwrap();
        assert!(again.unlock_with(old).is_err(), "the old password is spent");
        let new = vault::derive("battery staple", &again.challenge().unwrap()).unwrap();
        again.unlock_with(new).unwrap();
        assert_eq!(again.get("prod").as_deref(), Some("hunter2"));
    }

    #[tokio::test]
    async fn changing_the_master_password_of_a_locked_vault_unlocks_first() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut v = Vault::at(dir.path().join("vault.json"));
            let kdf = vault::Kdf::fresh(vault::Cost::cheap());
            let key = vault::derive("correct horse", &kdf).unwrap();
            v.create_with(kdf, key).unwrap();
            v.put("prod", "hunter2").unwrap();
        }
        let s = vault_secrets(&dir);
        assert_eq!(s.vault_status().await, (true, 1, false));

        let q = only(s.change_master().await.expect("a vault exists"));
        assert_eq!(
            q.prompt,
            vault::PROMPT_UNLOCK_REKEY,
            "says why it is asking"
        );
        // A wrong answer asks again, and the rekey is still owed afterwards.
        let q = only(s.provide(q.id, "wrong".into(), false).await);
        assert_eq!(q.prompt, vault::PROMPT_UNLOCK_WRONG);
        let q = only(s.provide(q.id, "correct horse".into(), false).await);
        assert_eq!(
            q.prompt,
            vault::PROMPT_REKEY,
            "unlocked, now the new password"
        );
        assert_eq!(
            s.provide(q.id, "battery staple".into(), false).await,
            Outcome::Done
        );

        let mut again = Vault::at(dir.path().join("vault.json"));
        let new = vault::derive("battery staple", &again.challenge().unwrap()).unwrap();
        again.unlock_with(new).unwrap();
        assert_eq!(again.get("prod").as_deref(), Some("hunter2"));
    }

    #[tokio::test]
    async fn there_is_nothing_to_change_or_remove_without_a_vault() {
        let dir = tempfile::tempdir().unwrap();
        let s = vault_secrets(&dir);
        assert_eq!(s.vault_status().await, (false, 0, false));
        assert!(s.change_master().await.is_err());
        assert!(s.remove_vault().await.is_err());
    }

    #[tokio::test]
    async fn removing_the_vault_takes_the_file_and_leaves_this_session_connected() {
        let dir = tempfile::tempdir().unwrap();
        let s = vault_secrets(&dir);
        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("prod", PW).await
        else {
            panic!("must ask")
        };
        let create = only(s.provide(id, "hunter2".into(), true).await);
        assert_eq!(
            s.provide(create.id, "correct horse".into(), false).await,
            Outcome::Done
        );

        assert_eq!(s.remove_vault().await, Ok(1));
        assert!(!dir.path().join("vault.json").exists());
        assert_eq!(s.vault_status().await, (false, 0, false));
        // The answer given this session is still this session's.
        assert!(matches!(s.ask("prod", PW).await, Ask::Cached(p) if p == "hunter2"));
    }

    #[tokio::test]
    async fn not_remembering_never_mentions_the_vault() {
        // Invariant 5, with the vault in the picture: an unticked box means
        // no master-password prompt either.
        let dir = tempfile::tempdir().unwrap();
        let s = vault_secrets(&dir);
        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("prod", PW).await
        else {
            panic!("must ask")
        };
        assert_eq!(s.provide(id, "hunter2".into(), false).await, Outcome::Done);
        assert!(!dir.path().join("vault.json").exists());
    }

    #[tokio::test]
    async fn a_host_in_the_vault_is_answered_after_one_unlock_and_never_prompted_for() {
        let dir = tempfile::tempdir().unwrap();
        {
            let s = vault_secrets(&dir);
            let Ask::Ask {
                id,
                waiter: _waiting,
            } = s.ask("prod", PW).await
            else {
                panic!("must ask")
            };
            let q = only(s.provide(id, "hunter2".into(), true).await);
            s.provide(q.id, "correct horse".into(), false).await;
        }
        // A new daemon lifetime: nothing in memory, the vault locked.
        let s = vault_secrets(&dir);
        let Ask::Unlock { question, waiter } = s.ask("prod", PW).await else {
            panic!("the vault holds prod, so the vault is what gets asked about")
        };
        assert_eq!(question.tag, vault::TAG);
        assert_eq!(question.prompt, vault::PROMPT_UNLOCK);
        // A second host in the same vault joins the unlock rather than raising
        // a second master-password dialog.
        let Ask::Joined { id: joined, .. } = s.ask("prod", PW).await else {
            panic!("must join the unlock already on screen")
        };
        assert_eq!(joined, question.id);

        assert_eq!(
            s.provide(question.id, "correct horse".into(), false).await,
            Outcome::Done
        );
        assert_eq!(
            s.wait(question.id, waiter).await.as_deref(),
            Some("hunter2")
        );
        // Cached now: the next ask for this host touches nothing.
        assert!(matches!(s.ask("prod", PW).await, Ask::Cached(_)));
    }

    #[tokio::test]
    async fn a_host_not_in_the_vault_never_triggers_a_master_password_prompt() {
        let dir = tempfile::tempdir().unwrap();
        {
            let s = vault_secrets(&dir);
            let Ask::Ask {
                id,
                waiter: _waiting,
            } = s.ask("prod", PW).await
            else {
                panic!("must ask")
            };
            let q = only(s.provide(id, "hunter2".into(), true).await);
            s.provide(q.id, "correct horse".into(), false).await;
        }
        let s = vault_secrets(&dir);
        assert!(
            matches!(s.ask("staging", PW).await, Ask::Ask { .. }),
            "staging is not in the vault, so staging is asked about directly"
        );
    }

    #[tokio::test]
    async fn a_wrong_master_password_asks_again_and_then_gives_up_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        {
            let s = vault_secrets(&dir);
            let Ask::Ask {
                id,
                waiter: _waiting,
            } = s.ask("prod", PW).await
            else {
                panic!("must ask")
            };
            let q = only(s.provide(id, "hunter2".into(), true).await);
            s.provide(q.id, "correct horse".into(), false).await;
        }
        let s = vault_secrets(&dir);
        let Ask::Unlock { question, waiter } = s.ask("prod", PW).await else {
            panic!("must want the vault opened")
        };
        let second = only(s.provide(question.id, "nope".into(), false).await);
        assert_eq!(second.prompt, vault::PROMPT_UNLOCK_WRONG);
        let third = only(s.provide(second.id, "still no".into(), false).await);
        assert_eq!(third.prompt, vault::PROMPT_UNLOCK_WRONG);
        // The last try. Giving up must not strand the host: it is asked for
        // its own password, in ssh's words, as if the vault were not there.
        let fallback = only(s.provide(third.id, "wrong again".into(), false).await);
        assert_eq!(fallback.tag, "prod");
        assert_eq!(fallback.prompt, PW);
        assert!(!s.vault_unlocked().await);
        assert_eq!(
            s.provide(fallback.id, "typed".into(), false).await,
            Outcome::Done
        );
        assert_eq!(s.wait(question.id, waiter).await.as_deref(), Some("typed"));
    }

    #[tokio::test]
    async fn refusing_to_unlock_asks_the_host_directly_and_stores_nothing() {
        let dir = tempfile::tempdir().unwrap();
        {
            let s = vault_secrets(&dir);
            let Ask::Ask {
                id,
                waiter: _waiting,
            } = s.ask("prod", PW).await
            else {
                panic!("must ask")
            };
            let q = only(s.provide(id, "hunter2".into(), true).await);
            s.provide(q.id, "correct horse".into(), false).await;
        }
        let s = vault_secrets(&dir);
        let Ask::Unlock { question, waiter } = s.ask("prod", PW).await else {
            panic!("must want the vault opened")
        };
        // Meanwhile a *save* for another host piles onto the same question.
        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("staging", PW).await
        else {
            panic!("staging is not in the vault")
        };
        assert_eq!(s.provide(id, "letmein".into(), true).await, Outcome::Done);

        let fallback = only(s.cancel(question.id).await);
        assert_eq!(fallback.tag, "prod");
        assert_eq!(
            s.provide(fallback.id, "typed".into(), false).await,
            Outcome::Done
        );
        assert_eq!(s.wait(question.id, waiter).await.as_deref(), Some("typed"));
        // staging was kept for the session only.
        assert!(matches!(s.ask("staging", PW).await, Ask::Cached(_)));
        assert!(!Vault::at(dir.path().join("vault.json")).holds("staging"));
    }

    #[tokio::test]
    async fn a_vault_already_open_stores_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        let s = vault_secrets(&dir);
        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("prod", PW).await
        else {
            panic!("must ask")
        };
        let q = only(s.provide(id, "hunter2".into(), true).await);
        s.provide(q.id, "correct horse".into(), false).await;

        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("staging", PW).await
        else {
            panic!("must ask")
        };
        assert_eq!(s.provide(id, "letmein".into(), true).await, Outcome::Done);
        assert!(Vault::at(dir.path().join("vault.json")).holds("staging"));
    }

    #[tokio::test]
    async fn forgetting_a_host_removes_it_from_the_vault_too() {
        let dir = tempfile::tempdir().unwrap();
        let s = vault_secrets(&dir);
        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("prod", PW).await
        else {
            panic!("must ask")
        };
        let q = only(s.provide(id, "hunter2".into(), true).await);
        s.provide(q.id, "correct horse".into(), false).await;
        assert!(s.forget("prod").await);
        assert!(!Vault::at(dir.path().join("vault.json")).holds("prod"));
        assert!(matches!(s.ask("prod", PW).await, Ask::Ask { .. }));
    }

    #[tokio::test]
    async fn the_keyring_setting_never_reaches_for_the_vault() {
        // The default. A user who never chose the vault must never see a
        // master-password prompt, whatever "remember" is ticked on.
        let dir = tempfile::tempdir().unwrap();
        let s = Secrets::with_vault(
            Vault::at(dir.path().join("vault.json")),
            Some(PasswordStore::Keyring),
        );
        let Ask::Ask {
            id,
            waiter: _waiting,
        } = s.ask("prod", PW).await
        else {
            panic!("must ask")
        };
        assert_eq!(s.provide(id, "hunter2".into(), true).await, Outcome::Done);
        assert!(!dir.path().join("vault.json").exists());
    }
}
