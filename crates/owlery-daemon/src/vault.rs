// SPDX-License-Identifier: GPL-3.0-or-later

//! Passwords kept in a file Owlery encrypts itself, for desktops with nowhere
//! else to keep them.
//!
//! The keyring is where a password belongs (`keyring.rs`): the desktop already
//! guards it, unlocks it at login, and Owlery then holds no secret material at
//! rest at all. But a Secret Service is a desktop-environment thing, and the
//! people who administer servers for a living often run without one
//! — a bare window manager, a headless box reached over VNC, a gnome-keyring
//! that broke in an upgrade. For them "remember this password" has meant
//! "type it every time", which is the WinSCP complaint with the roles swapped.
//! This is the answer: one file, encrypted under a master password the user
//! chooses, opened once per daemon lifetime.
//!
//! **This is the one place the daemon owns cryptography, and it is a
//! qualification of invariant 13, not a breach of it.** That invariant is
//! about the *wire*: we spawn `ssh` rather than reimplement it so that no
//! dependency of ours decides which ciphers or authentication methods a user
//! may use. A file on the user's own disk is a different question — there is
//! no system component that will encrypt it for us once we have established
//! there is no keyring, so the choice was to link a KDF and an AEAD or to ship
//! the feature as plaintext. The primitives are the boring ones: argon2id for the key
//! (memory-hard, so a stolen file costs real hardware to guess at) and
//! XChaCha20-Poly1305 for each entry (a 24-byte nonce drawn at random is safe,
//! which is what makes "fresh nonce per write" a rule with no counter to lose).
//! Both come from RustCrypto, pure Rust, no C library.
//!
//! **The blast radius is bounded to this file.** A user on the keyring — the
//! default — never constructs a `Vault` with anything in it, and none of this
//! runs. `secrets.rs` consults it only when the file exists and holds the host
//! being asked about, or when the user has chosen it in Settings and ticked
//! "remember".
//!
//! What the file reveals to someone who can read it (it is `0600`, so that is
//! root or the user): the host aliases it holds entries for, in the clear.
//! They are the same names as `~/.ssh/config` beside it, and keeping them
//! readable is what lets `forget(host)` and "is this host in the vault?" work
//! without a master password — which matters, because the daemon must never
//! ask for the master password on behalf of a host that is not in here.
//!
//! What it cannot reveal: any password, or whether a guessed master password
//! is right without paying the KDF for each guess. The verifier is a sealed
//! constant, so a wrong master password is detected before any entry is read
//! and an attacker gets no oracle cheaper than the KDF.
//!
//! **A forgotten master password is a lost vault.** There is no recovery
//! path, on purpose: any way for Owlery to open the file without the password
//! would be a way for anyone else to. The prompt says so before the password
//! is chosen.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit, OsRng, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

/// The tag the daemon puts on a question that is about the vault rather than
/// about a host. Reserved: a `Host` line cannot contain a colon, so no ssh
/// alias can collide with it. The window keys its prompt kinds off this.
pub const TAG: &str = "owlery:vault";
/// The prompt strings that travel with [`TAG`]. The daemon chooses; the
/// window renders. Kept as words rather than numbers so a `busctl monitor`
/// trace reads as what it is.
pub const PROMPT_CREATE: &str = "create";
pub const PROMPT_UNLOCK: &str = "unlock";
pub const PROMPT_UNLOCK_WRONG: &str = "unlock:wrong";
/// Choose a *new* master password for a vault that is open. Create-shaped —
/// the window asks twice — but it is not a creation, and the sentence around
/// it has to say what happens to the passwords already inside.
pub const PROMPT_REKEY: &str = "rekey";
/// Unlock, on the way to a rekey. The generic unlock explains itself with "a
/// password you asked Owlery to remember is in the vault", which is not why
/// this one is on screen; the user clicked a button and should be told so.
pub const PROMPT_UNLOCK_REKEY: &str = "unlock:rekey";

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
/// What the verifier seals. Any constant would do; a recognisable one makes a
/// debugging session shorter.
const VERIFIER_PLAINTEXT: &[u8] = b"owlery vault v1";
const VERIFIER_AAD: &[u8] = b"verifier";
const VERSION: u32 = 1;

/// How expensive the key derivation is.
///
/// The standard cost is what the file gets. `cheap` exists for the tests,
/// which would otherwise spend most of a second per vault on a function whose
/// correctness is not what they are testing — the point of a memory-hard KDF
/// is that it is slow, and a test suite is where that virtue is a cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cost {
    /// Memory, in KiB.
    pub memory_kib: u32,
    /// Passes.
    pub passes: u32,
    /// Lanes.
    pub lanes: u32,
}

impl Cost {
    /// 64 MiB, three passes, one lane — the OWASP recommendation for argon2id
    /// as of 2024, and well under a second on anything that runs a desktop.
    #[must_use]
    pub const fn standard() -> Cost {
        Cost {
            memory_kib: 64 * 1024,
            passes: 3,
            lanes: 1,
        }
    }

    /// The smallest parameters argon2 accepts. For tests only; a vault created
    /// with this is not protected by the KDF in any meaningful way.
    #[must_use]
    pub const fn cheap() -> Cost {
        Cost {
            memory_kib: 8,
            passes: 1,
            lanes: 1,
        }
    }
}

/// The key derivation parameters, as written in the file. Everything needed
/// to turn the master password back into the key, and nothing secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kdf {
    salt: String,
    memory_kib: u32,
    passes: u32,
    lanes: u32,
}

impl Kdf {
    /// New parameters with a fresh random salt.
    #[must_use]
    pub fn fresh(cost: Cost) -> Kdf {
        let mut salt = [0u8; 16];
        chacha20poly1305::aead::rand_core::RngCore::fill_bytes(&mut OsRng, &mut salt);
        Kdf {
            salt: B64.encode(salt),
            memory_kib: cost.memory_kib,
            passes: cost.passes,
            lanes: cost.lanes,
        }
    }
}

/// A derived key. Wiped when dropped: it is the one secret that unlocks every
/// other, and a heap page that still holds it after the daemon is done is a
/// heap page a core dump would carry.
pub struct Key([u8; 32]);

impl Drop for Key {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(…)")
    }
}

/// Turn a master password into the key, under `kdf`.
///
/// Slow by design, and synchronous: call it off the async runtime
/// (`spawn_blocking`) and, above all, not while holding the secrets lock, or
/// every host waits behind one person typing.
pub fn derive(master: &str, kdf: &Kdf) -> Result<Key, Error> {
    let salt = B64
        .decode(&kdf.salt)
        .map_err(|e| Error::Broken(format!("the vault's salt is not base64: {e}")))?;
    let params = argon2::Params::new(kdf.memory_kib, kdf.passes, kdf.lanes, Some(32))
        .map_err(|e| Error::Broken(format!("the vault's KDF parameters are invalid: {e}")))?;
    let argon = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut out = [0u8; 32];
    argon
        .hash_password_into(master.as_bytes(), &salt, &mut out)
        .map_err(|e| Error::Broken(format!("key derivation failed: {e}")))?;
    Ok(Key(out))
}

/// One sealed value: a random nonce and the ciphertext with its tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Sealed {
    nonce: String,
    ciphertext: String,
}

fn seal(key: &Key, aad: &[u8], plaintext: &[u8]) -> Result<Sealed, Error> {
    let cipher = XChaCha20Poly1305::new((&key.0).into());
    let mut nonce = [0u8; 24];
    chacha20poly1305::aead::rand_core::RngCore::fill_bytes(&mut OsRng, &mut nonce);
    let ciphertext = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| Error::Broken("encryption failed".to_owned()))?;
    Ok(Sealed {
        nonce: B64.encode(nonce),
        ciphertext: B64.encode(ciphertext),
    })
}

/// `None` for a wrong key *or* a tampered entry: the AEAD cannot tell them
/// apart, and neither can anyone else, which is the property being paid for.
fn open(key: &Key, aad: &[u8], sealed: &Sealed) -> Option<Vec<u8>> {
    let nonce = B64.decode(&sealed.nonce).ok()?;
    let ciphertext = B64.decode(&sealed.ciphertext).ok()?;
    if nonce.len() != 24 {
        return None;
    }
    let cipher = XChaCha20Poly1305::new((&key.0).into());
    cipher
        .decrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &ciphertext,
                aad,
            },
        )
        .ok()
}

/// The file on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct File {
    version: u32,
    kdf: Kdf,
    verifier: Sealed,
    /// Keyed by host alias, in the clear — see the module doc.
    entries: BTreeMap<String, Sealed>,
}

/// What is on disk, as last read.
#[derive(Debug)]
enum Disk {
    Absent,
    Present(File),
    /// There, and not readable as a vault. Never written over: it may be a
    /// vault from a newer Owlery, or one a user is halfway through repairing,
    /// and either way the passwords in it are theirs.
    Broken(String),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the vault is locked")]
    Locked,
    #[error("there is no vault")]
    NoVault,
    #[error("a vault already exists")]
    AlreadyExists,
    /// The password did not open it. Said without qualification because the
    /// AEAD cannot say more: a tampered verifier looks exactly the same.
    #[error("that is not the vault's master password")]
    Wrong,
    #[error("the vault file cannot be used: {0}")]
    Broken(String),
    #[error("{0}")]
    Io(#[from] io::Error),
}

/// The vault: a path, what is on disk, and — once unlocked — the key.
#[derive(Debug)]
pub struct Vault {
    path: PathBuf,
    disk: Disk,
    key: Option<Key>,
}

impl Vault {
    /// The vault at `path`, read now. A missing file is an empty, uncreated
    /// vault; an unreadable one is remembered as broken and left alone.
    #[must_use]
    pub fn at(path: impl Into<PathBuf>) -> Vault {
        let path = path.into();
        let disk = match std::fs::read(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Disk::Absent,
            Err(e) => Disk::Broken(format!("could not read {}: {e}", path.display())),
            Ok(body) => match serde_json::from_slice::<File>(&body) {
                Ok(file) if file.version == VERSION => Disk::Present(file),
                Ok(file) => Disk::Broken(format!(
                    "{} is a version {} vault and this Owlery reads version {VERSION}",
                    path.display(),
                    file.version
                )),
                Err(e) => Disk::Broken(format!("{} is not a vault: {e}", path.display())),
            },
        };
        if let Disk::Broken(why) = &disk {
            tracing::warn!("{why} — it will not be touched");
        }
        Vault {
            path,
            disk,
            key: None,
        }
    }

    /// Where a real daemon keeps it: beside the queue, in the state directory.
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        crate::service::state_dir()
            .ok()
            .map(|d| d.join("vault.json"))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether a usable vault file exists.
    #[must_use]
    pub fn exists(&self) -> bool {
        matches!(self.disk, Disk::Present(_))
    }

    /// Whether an entry is held for `tag`. Answerable while locked, which is
    /// what lets the daemon avoid asking for a master password on behalf of a
    /// host that would gain nothing from it.
    #[must_use]
    pub fn holds(&self, tag: &str) -> bool {
        matches!(&self.disk, Disk::Present(f) if f.entries.contains_key(tag))
    }

    /// The tags of every entry, without opening any. Answerable while locked.
    #[must_use]
    pub fn tags(&self) -> Vec<String> {
        match &self.disk {
            Disk::Present(f) => f.entries.keys().cloned().collect(),
            _ => Vec::new(),
        }
    }

    /// How many entries the file holds.
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.disk {
            Disk::Present(f) => f.entries.len(),
            _ => 0,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn is_unlocked(&self) -> bool {
        self.key.is_some()
    }

    /// The parameters a master password has to be run through to open this
    /// vault. `None` when there is nothing to open.
    #[must_use]
    pub fn challenge(&self) -> Option<Kdf> {
        match &self.disk {
            Disk::Present(f) => Some(f.kdf.clone()),
            _ => None,
        }
    }

    /// Create the file, with `key` derived from a master password under `kdf`.
    ///
    /// Two steps rather than one `create(master)` so the caller can run the
    /// derivation somewhere it will not block — see [`derive`].
    pub fn create_with(&mut self, kdf: Kdf, key: Key) -> Result<(), Error> {
        match &self.disk {
            Disk::Absent => {}
            Disk::Present(_) => return Err(Error::AlreadyExists),
            Disk::Broken(why) => return Err(Error::Broken(why.clone())),
        }
        let verifier = seal(&key, VERIFIER_AAD, VERIFIER_PLAINTEXT)?;
        let file = File {
            version: VERSION,
            kdf,
            verifier,
            entries: BTreeMap::new(),
        };
        write_atomically(&self.path, &file)?;
        self.disk = Disk::Present(file);
        self.key = Some(key);
        tracing::info!(path = %self.path.display(), "created the vault");
        Ok(())
    }

    /// Open the vault with a derived key. [`Error::Wrong`] is the only failure
    /// a correct file can produce.
    pub fn unlock_with(&mut self, key: Key) -> Result<(), Error> {
        let file = match &self.disk {
            Disk::Present(f) => f,
            Disk::Absent => return Err(Error::NoVault),
            Disk::Broken(why) => return Err(Error::Broken(why.clone())),
        };
        match open(&key, VERIFIER_AAD, &file.verifier) {
            Some(plain) if plain == VERIFIER_PLAINTEXT => {
                self.key = Some(key);
                tracing::info!(entries = file.entries.len(), "unlocked the vault");
                Ok(())
            }
            _ => Err(Error::Wrong),
        }
    }

    /// Forget the key. The file is untouched.
    pub fn lock(&mut self) {
        self.key = None;
    }

    /// Re-seal every entry under a new master password, and answer how many.
    ///
    /// Needs the vault open: the entries are decrypted with the key in hand and
    /// sealed again with the new one, so a rekey is proof of the old password
    /// by construction rather than by a check. All or nothing — an entry that
    /// does not decrypt fails the whole rekey and the file is left as it was,
    /// because a vault that silently dropped one password while announcing a
    /// new master password would lose exactly the thing it exists to keep.
    pub fn rekey(&mut self, kdf: Kdf, key: Key) -> Result<usize, Error> {
        let old = self.key.as_ref().ok_or(Error::Locked)?;
        let file = match &self.disk {
            Disk::Present(f) => f,
            Disk::Absent => return Err(Error::NoVault),
            Disk::Broken(why) => return Err(Error::Broken(why.clone())),
        };
        let mut entries = BTreeMap::new();
        for (tag, sealed) in &file.entries {
            let plain = open(old, tag.as_bytes(), sealed).ok_or_else(|| {
                Error::Broken(format!(
                    "the entry for {tag} did not decrypt — nothing was changed"
                ))
            })?;
            entries.insert(tag.clone(), seal(&key, tag.as_bytes(), &plain)?);
        }
        let next = File {
            version: VERSION,
            kdf,
            verifier: seal(&key, VERIFIER_AAD, VERIFIER_PLAINTEXT)?,
            entries,
        };
        write_atomically(&self.path, &next)?;
        let n = next.entries.len();
        self.disk = Disk::Present(next);
        self.key = Some(key);
        tracing::info!(entries = n, "changed the vault's master password");
        Ok(n)
    }

    /// Remove the vault, and with it every password inside, answering how many.
    ///
    /// Works locked: the file is the user's and deleting it never needed the
    /// master password — this is the documented way out for a forgotten one.
    /// A broken file is still left alone, as everywhere else.
    pub fn dissolve(&mut self) -> Result<usize, Error> {
        let n = match &self.disk {
            Disk::Present(f) => f.entries.len(),
            Disk::Absent => return Err(Error::NoVault),
            Disk::Broken(why) => return Err(Error::Broken(why.clone())),
        };
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.disk = Disk::Absent;
        self.key = None;
        tracing::info!(entries = n, path = %self.path.display(), "removed the vault");
        Ok(n)
    }

    /// The secret for `tag`, if the vault is open and holds one it can read.
    ///
    /// `None` also for an entry that will not decrypt — which, given the
    /// verifier passed, means the entry was altered. Logged, because that is
    /// worth a person's attention, but not an error to the caller: their next
    /// step is to ask the human, same as for any other missing password.
    #[must_use]
    pub fn get(&self, tag: &str) -> Option<String> {
        let key = self.key.as_ref()?;
        let Disk::Present(file) = &self.disk else {
            return None;
        };
        let sealed = file.entries.get(tag)?;
        match open(key, tag.as_bytes(), sealed) {
            Some(plain) => String::from_utf8(plain).ok(),
            None => {
                tracing::warn!(tag, "a vault entry did not decrypt — it has been altered");
                None
            }
        }
    }

    /// Store `secret` for `tag`, replacing any earlier one. Needs the vault open.
    pub fn put(&mut self, tag: &str, secret: &str) -> Result<(), Error> {
        let key = self.key.as_ref().ok_or(Error::Locked)?;
        let sealed = seal(key, tag.as_bytes(), secret.as_bytes())?;
        let Disk::Present(file) = &mut self.disk else {
            return Err(Error::NoVault);
        };
        let mut next = file.clone();
        next.entries.insert(tag.to_owned(), sealed);
        write_atomically(&self.path, &next)?;
        *file = next;
        Ok(())
    }

    /// Drop the entry for `tag`. Works while locked — removing a sealed blob
    /// needs no key — so "forget this password" cannot be refused by a vault
    /// nobody has opened this session.
    pub fn forget(&mut self, tag: &str) -> bool {
        let Disk::Present(file) = &mut self.disk else {
            return false;
        };
        if !file.entries.contains_key(tag) {
            return false;
        }
        let mut next = file.clone();
        next.entries.remove(tag);
        match write_atomically(&self.path, &next) {
            Ok(()) => {
                *file = next;
                true
            }
            Err(e) => {
                tracing::warn!(tag, "could not write the vault after forgetting: {e}");
                false
            }
        }
    }
}

/// Temp file beside the target, `0600` from the first byte, fsync, rename —
/// the same shape as `Queue::save`, plus the mode: a vault that was briefly
/// world-readable was briefly not a vault.
fn write_atomically(path: &Path, file: &File) -> Result<(), Error> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(file).map_err(io::Error::other)?;
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&body)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().expect("tempdir");
        let vault = Vault::at(dir.path().join("vault.json"));
        (dir, vault)
    }

    fn created(master: &str) -> (tempfile::TempDir, Vault) {
        let (dir, mut vault) = fresh();
        let kdf = Kdf::fresh(Cost::cheap());
        let key = derive(master, &kdf).expect("derive");
        vault.create_with(kdf, key).expect("create");
        (dir, vault)
    }

    #[test]
    fn a_rekeyed_vault_opens_with_the_new_master_password_only() {
        let (_dir, mut vault) = created("correct horse");
        vault.put("prod", "hunter2").expect("put");
        vault.put("staging", "swordfish").expect("put");
        let kdf = Kdf::fresh(Cost::cheap());
        let key = derive("battery staple", &kdf).expect("derive");
        assert_eq!(vault.rekey(kdf, key).expect("rekey"), 2);
        // Still open, still readable, under the new key.
        assert_eq!(vault.get("prod").as_deref(), Some("hunter2"));
        let path = vault.path().to_path_buf();
        drop(vault);

        let mut again = Vault::at(path.clone());
        let old = derive("correct horse", &again.challenge().unwrap()).unwrap();
        assert!(matches!(again.unlock_with(old), Err(Error::Wrong)));
        let new = derive("battery staple", &again.challenge().unwrap()).unwrap();
        again.unlock_with(new).expect("the new password opens it");
        assert_eq!(again.get("prod").as_deref(), Some("hunter2"));
        assert_eq!(again.get("staging").as_deref(), Some("swordfish"));
    }

    #[test]
    fn a_locked_vault_cannot_be_rekeyed() {
        let (_dir, mut vault) = created("correct horse");
        vault.lock();
        let kdf = Kdf::fresh(Cost::cheap());
        let key = derive("battery staple", &kdf).expect("derive");
        assert!(matches!(vault.rekey(kdf, key), Err(Error::Locked)));
    }

    #[test]
    fn dissolving_removes_the_file_and_says_how_many_it_took() {
        let (_dir, mut vault) = created("correct horse");
        vault.put("prod", "hunter2").expect("put");
        vault.lock();
        assert_eq!(vault.dissolve().expect("dissolve"), 1);
        assert!(!vault.exists());
        assert!(!vault.path().exists());
        assert!(matches!(vault.dissolve(), Err(Error::NoVault)));
        // And a fresh one can be created in its place.
        let kdf = Kdf::fresh(Cost::cheap());
        let key = derive("new", &kdf).unwrap();
        vault.create_with(kdf, key).expect("create again");
    }

    #[test]
    fn a_password_comes_back_from_a_vault_reopened_off_disk() {
        // The whole feature: what one daemon lifetime stores, the next reads.
        let (_dir, mut vault) = created("correct horse");
        vault.put("prod", "hunter2").expect("put");
        let path = vault.path().to_path_buf();
        drop(vault);

        let mut again = Vault::at(path);
        assert!(again.exists());
        assert!(again.holds("prod"), "known while still locked");
        assert!(!again.holds("staging"));
        assert!(!again.is_unlocked());
        assert_eq!(again.get("prod"), None, "nothing is readable while locked");

        let key = derive(
            "correct horse",
            &again.challenge().expect("has a challenge"),
        )
        .expect("derive");
        again.unlock_with(key).expect("unlock");
        assert_eq!(again.get("prod").as_deref(), Some("hunter2"));
    }

    #[test]
    fn a_wrong_master_password_is_refused_before_any_entry_is_read() {
        let (_dir, mut vault) = created("correct horse");
        vault.put("prod", "hunter2").expect("put");
        let mut again = Vault::at(vault.path().to_path_buf());
        let key = derive("battery staple", &again.challenge().unwrap()).unwrap();
        assert!(matches!(again.unlock_with(key), Err(Error::Wrong)));
        assert!(!again.is_unlocked());
        assert_eq!(again.get("prod"), None);
    }

    #[test]
    fn a_tampered_entry_yields_nothing_rather_than_something_else() {
        // The AEAD tag is what turns "somebody edited the file" into "no
        // password" instead of into a corrupted password sent to a server.
        let (_dir, mut vault) = created("correct horse");
        vault.put("prod", "hunter2").expect("put");
        let path = vault.path().to_path_buf();
        let body = std::fs::read_to_string(&path).unwrap();
        let mut file: File = serde_json::from_str(&body).unwrap();
        let sealed = file.entries.get_mut("prod").unwrap();
        let mut bytes = B64.decode(&sealed.ciphertext).unwrap();
        bytes[0] ^= 0x01;
        sealed.ciphertext = B64.encode(bytes);
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();

        let mut again = Vault::at(path);
        let key = derive("correct horse", &again.challenge().unwrap()).unwrap();
        again.unlock_with(key).expect("the verifier is intact");
        assert_eq!(again.get("prod"), None);
    }

    #[test]
    fn an_entry_sealed_for_one_host_cannot_be_moved_to_another() {
        // The host name is authenticated data, so swapping two blobs in the
        // file gives neither host the other's password.
        let (_dir, mut vault) = created("correct horse");
        vault.put("prod", "hunter2").expect("put");
        vault.put("staging", "letmein").expect("put");
        let path = vault.path().to_path_buf();
        let mut file: File =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let prod = file.entries.remove("prod").unwrap();
        let staging = file.entries.remove("staging").unwrap();
        file.entries.insert("prod".to_owned(), staging);
        file.entries.insert("staging".to_owned(), prod);
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();

        let mut again = Vault::at(path);
        let key = derive("correct horse", &again.challenge().unwrap()).unwrap();
        again.unlock_with(key).unwrap();
        assert_eq!(again.get("prod"), None);
        assert_eq!(again.get("staging"), None);
    }

    #[test]
    fn the_file_is_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, mut vault) = created("correct horse");
        vault.put("prod", "hunter2").expect("put");
        let mode = std::fs::metadata(vault.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "{mode:o}");
        // And nothing readable is in it.
        let body = std::fs::read_to_string(vault.path()).unwrap();
        assert!(!body.contains("hunter2"));
        assert!(!body.contains("correct horse"));
    }

    #[test]
    fn forgetting_one_host_leaves_the_others_and_needs_no_key() {
        let (_dir, mut vault) = created("correct horse");
        vault.put("prod", "hunter2").expect("put");
        vault.put("staging", "letmein").expect("put");
        let mut again = Vault::at(vault.path().to_path_buf());
        assert!(!again.is_unlocked());
        assert!(again.forget("prod"));
        assert!(!again.forget("prod"), "already gone");
        assert!(!again.holds("prod"));
        assert!(again.holds("staging"));
        // ...and it is gone on disk, not only in memory.
        assert!(!Vault::at(vault.path().to_path_buf()).holds("prod"));
    }

    #[test]
    fn a_locked_vault_refuses_to_store_and_an_absent_one_refuses_to_open() {
        let (_dir, mut vault) = fresh();
        assert!(!vault.exists());
        assert!(matches!(vault.put("prod", "x"), Err(Error::Locked)));
        assert!(vault.challenge().is_none());
        let kdf = Kdf::fresh(Cost::cheap());
        let key = derive("anything", &kdf).unwrap();
        assert!(matches!(vault.unlock_with(key), Err(Error::NoVault)));
    }

    #[test]
    fn a_vault_is_never_created_over_something_that_is_not_one() {
        // Whatever is there may be a newer vault, or one being repaired by
        // hand. Either way the passwords in it are the user's, not ours to
        // replace with an empty file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.json");
        std::fs::write(&path, b"not json").unwrap();
        let mut vault = Vault::at(&path);
        assert!(!vault.exists());
        let kdf = Kdf::fresh(Cost::cheap());
        let key = derive("x", &kdf).unwrap();
        assert!(matches!(vault.create_with(kdf, key), Err(Error::Broken(_))));
        assert_eq!(std::fs::read(&path).unwrap(), b"not json");
    }

    #[test]
    fn creating_twice_is_refused() {
        let (_dir, mut vault) = created("one");
        let kdf = Kdf::fresh(Cost::cheap());
        let key = derive("two", &kdf).unwrap();
        assert!(matches!(
            vault.create_with(kdf, key),
            Err(Error::AlreadyExists)
        ));
    }

    #[test]
    fn every_seal_draws_a_fresh_nonce() {
        // Storing the same password twice must not produce the same bytes:
        // nonce reuse is the one thing XChaCha20-Poly1305 cannot survive.
        let (_dir, mut vault) = created("correct horse");
        vault.put("prod", "hunter2").unwrap();
        let first: File =
            serde_json::from_str(&std::fs::read_to_string(vault.path()).unwrap()).unwrap();
        vault.put("prod", "hunter2").unwrap();
        let second: File =
            serde_json::from_str(&std::fs::read_to_string(vault.path()).unwrap()).unwrap();
        assert_ne!(first.entries["prod"].nonce, second.entries["prod"].nonce);
        assert_ne!(
            first.entries["prod"].ciphertext,
            second.entries["prod"].ciphertext
        );
    }
}
