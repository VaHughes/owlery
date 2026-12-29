// SPDX-License-Identifier: GPL-3.0-or-later

//! OpenSSH's `~/.ssh/known_hosts`, read and written in OpenSSH's own format.
//!
//! Owlery respects the user's SSH world:
//! no parallel universe of hosts, no proprietary
//! fingerprint cache that asks the user to re-verify a server their `ssh`
//! already trusts. That means this module speaks the real file, byte-compatibly
//! — the format authority is `man 8 sshd`, "SSH_KNOWN_HOSTS FILE FORMAT", and
//! every behaviour here was checked against actual `ssh-keyscan` / `ssh-keygen`
//! output rather than inferred (see the tests, whose fixtures are captured from
//! OpenSSH 10.5).
//!
//! Two failure directions matter, and they are not symmetric:
//!
//! * **Reading too little** — failing to recognise an entry OpenSSH would
//!   accept — makes Owlery show the host-key alarm for a host the user is
//!   perfectly safe on, which trains them to click through the one dialog they
//!   must never click through. Hashed entries (`HashKnownHosts yes`) are the
//!   big risk here, so they are fully supported. Parsing is permissive where
//!   permissiveness cannot create false trust.
//! * **Writing wrongly** — corrupting a file the user's other tools depend on.
//!   So writes are append-only, never rewrite or reorder, and every field is
//!   validated before it goes anywhere near the file.
//!
//! This module does not gate connections. `ssh(1)` under
//! `StrictHostKeyChecking=yes` remains the enforcement point (see
//! [`crate::SystemSsh`]); this exists so the UI can *explain* — show what is
//! known before connecting, run the first-connect recording flow, and render
//! the mismatch alarm with the same `SHA256:` fingerprint strings the user can
//! cross-check with `ssh-keygen -lf`.

use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::{alphabet, Engine};
use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Base64 with padding accepted but not required. OpenSSH pads (ecdsa blobs and
/// hashed-entry salts end in `=`), but ed25519/rsa blobs happen to be a
/// multiple of three bytes, so unpadded lines also exist in the wild from other
/// tools. Rejecting either flavour would mean reporting a known host as
/// unknown, which is the failure this module exists to prevent; accepting both
/// cannot create false trust because the decoded bytes still have to match.
const B64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// One public key as it appears on a known_hosts line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKey {
    /// The key-type token, e.g. `ssh-ed25519`.
    pub keytype: String,
    /// The base64 exactly as written in the file — kept verbatim so what the
    /// UI shows is what the file says.
    pub key_b64: String,
    /// Decoded key blob. Private: equality and fingerprints go through the
    /// decoded bytes so that padded and unpadded encodings of the same key
    /// compare equal.
    blob: Vec<u8>,
}

impl HostKey {
    /// The `SHA256:...` fingerprint `ssh-keygen -lf` prints — base64 of the
    /// SHA-256 of the key blob, *without* padding. This is the string a user
    /// will compare against a server's console or documentation, so the format
    /// has to match OpenSSH glyph-for-glyph.
    pub fn fingerprint(&self) -> String {
        fingerprint_blob(&self.blob)
    }
}

/// Fingerprint a bare base64 key (e.g. straight from `ssh-keyscan` output)
/// without building a [`HostKey`]. `None` when the base64 does not decode.
pub fn fingerprint(key_b64: &str) -> Option<String> {
    let blob = B64.decode(key_b64.trim()).ok()?;
    Some(fingerprint_blob(&blob))
}

fn fingerprint_blob(blob: &[u8]) -> String {
    format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(blob)))
}

/// Everything the file says about one host and port. Split by marker because
/// the three kinds mean different things to the UI: `trusted` keys render as
/// the host's identity, `revoked` keys must render as an alarm no matter what
/// else matches, and `cert_authorities` grant nothing for a plain host key
/// (they vouch for certificates, which Owlery does not validate — see the
/// module docs on unsupported corners).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lookup {
    pub trusted: Vec<HostKey>,
    pub revoked: Vec<HostKey>,
    pub cert_authorities: Vec<HostKey>,
}

impl Lookup {
    /// True when the file says nothing at all about the host — the
    /// first-connect case.
    pub fn is_unknown(&self) -> bool {
        self.trusted.is_empty() && self.revoked.is_empty() && self.cert_authorities.is_empty()
    }
}

/// What a key a server just presented means, given the file. Mirrors OpenSSH's
/// own classification (`HOST_OK` / `HOST_NEW` / `HOST_CHANGED` / revoked) so
/// Owlery never claims more or less than `ssh` itself would.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyCheck {
    /// Nothing trusted is recorded for this host: the first-connect flow.
    Unknown,
    /// The presented key is in the file for this host. The safe case.
    Trusted,
    /// The presented key matches an `@revoked` entry. Checked before anything
    /// else — a revoked key must never be reported as trusted, even if a stale
    /// duplicate line still lists it as such.
    Revoked,
    /// The host is known with a key of the *same type*, and it is a different
    /// key. This is the host-key alarm; `known` carries what the file expects
    /// so the UI can show both fingerprints side by side.
    Mismatch { known: Vec<HostKey> },
    /// The host is known, but only under other key types — OpenSSH's
    /// HOST_NEW-with-a-note, e.g. a server that grew an ed25519 key beside its
    /// recorded rsa one. Deliberately not folded into `Mismatch`: a full alarm
    /// here would fire on every legitimate key-type rotation and teach the
    /// user to dismiss it. The UI decides how loudly to say it.
    NewKeyType { known: Vec<HostKey> },
}

/// A parsed known_hosts file. Parsing never fails as a whole: OpenSSH skips
/// lines it cannot read rather than rejecting the file, and so does this —
/// otherwise one stray line would make every host "unknown" at once.
#[derive(Debug, Clone, Default)]
pub struct KnownHosts {
    entries: Vec<Entry>,
    /// 1-based line numbers that were neither parseable nor comments. Kept so
    /// diagnostics can point at the exact line instead of shrugging.
    malformed: Vec<usize>,
}

#[derive(Debug, Clone)]
struct Entry {
    marker: Option<Marker>,
    hosts: Hosts,
    key: HostKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    CertAuthority,
    Revoked,
}

#[derive(Debug, Clone)]
enum Hosts {
    /// Comma-separated patterns: literal names, `[host]:port` forms, `*`/`?`
    /// wildcards, `!` negations.
    Patterns(Vec<String>),
    /// `|1|salt|hash`: HMAC-SHA1 keyed by `salt` over the host string. Only
    /// ever one hashed name per line, and wildcards do not apply (man 8 sshd).
    Hashed { salt: Vec<u8>, hash: Vec<u8> },
}

impl KnownHosts {
    /// Read `path`. A missing file is an empty database, not an error — that is
    /// simply a machine that has not connected anywhere yet, and `ssh` treats
    /// it the same way.
    pub fn load(path: &Path) -> io::Result<KnownHosts> {
        match std::fs::read(path) {
            // Lossy, on purpose: one invalid UTF-8 byte should ruin its own
            // line (the replacement character fails that line's parse), not
            // turn the whole file into an io::Error and every host unknown.
            Ok(bytes) => Ok(Self::parse(&String::from_utf8_lossy(&bytes))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(KnownHosts::default()),
            Err(e) => Err(e),
        }
    }

    /// Parse file content. Separate from [`KnownHosts::load`] so tests and
    /// previews need no filesystem.
    pub fn parse(text: &str) -> KnownHosts {
        let mut kh = KnownHosts::default();
        for (idx, line) in text.lines().enumerate() {
            match parse_line(line) {
                Parsed::Ignore => {}
                Parsed::Entry(e) => kh.entries.push(e),
                Parsed::Malformed => kh.malformed.push(idx + 1),
            }
        }
        kh
    }

    /// 1-based numbers of lines that were skipped as unreadable.
    pub fn malformed_lines(&self) -> &[usize] {
        &self.malformed
    }

    /// Everything recorded for `host` at `port`.
    ///
    /// Port 22 hosts are stored bare (`example.com`), any other port as
    /// `[example.com]:2222` — the exact strings OpenSSH writes and looks up,
    /// confirmed against `ssh-keyscan -p`. Matching is case-insensitive, as
    /// `ssh` lowercases host names before touching the file.
    pub fn lookup(&self, host: &str, port: u16) -> Lookup {
        let name = hostspec(host, port);
        let mut out = Lookup::default();
        for e in &self.entries {
            if !entry_matches(e, &name) {
                continue;
            }
            match e.marker {
                None => out.trusted.push(e.key.clone()),
                Some(Marker::Revoked) => out.revoked.push(e.key.clone()),
                Some(Marker::CertAuthority) => out.cert_authorities.push(e.key.clone()),
            }
        }
        out
    }

    /// Classify a key a server just presented. Revocation wins over everything;
    /// after that the outcomes follow OpenSSH's own ladder (see [`KeyCheck`]).
    pub fn check(&self, host: &str, port: u16, keytype: &str, key_b64: &str) -> KeyCheck {
        let known = self.lookup(host, port);
        // A presented key that does not decode can never match anything, but
        // the host's standing in the file still determines the outcome below.
        let presented = B64.decode(key_b64.trim()).ok();
        if let Some(blob) = &presented {
            let same = |k: &HostKey| k.keytype == keytype && &k.blob == blob;
            if known.revoked.iter().any(same) {
                return KeyCheck::Revoked;
            }
            if known.trusted.iter().any(same) {
                return KeyCheck::Trusted;
            }
        }
        if known.trusted.is_empty() {
            KeyCheck::Unknown
        } else if known.trusted.iter().any(|k| k.keytype == keytype) {
            KeyCheck::Mismatch {
                known: known.trusted,
            }
        } else {
            KeyCheck::NewKeyType {
                known: known.trusted,
            }
        }
    }
}

/// Record a newly trusted host key, creating the file with mode 0600 if it does
/// not exist.
///
/// Append-only, deliberately: this is the user's file and other tools hold
/// state in it (comments, ordering, hashed entries, CA lines we only partly
/// understand). Rewriting it to "clean up" is how a client corrupts someone's
/// SSH world; adding one well-formed line at the end is the whole write story.
///
/// If the existing file does not end in a newline (a hand edit, or a tool that
/// crashed mid-write), a newline is inserted first — appending straight onto a
/// dangling line would splice our host into someone else's entry, corrupting
/// both.
pub fn append(path: &Path, host: &str, port: u16, keytype: &str, key_b64: &str) -> io::Result<()> {
    let bad = |msg: String| io::Error::new(io::ErrorKind::InvalidInput, msg);

    // Field validation is an injection guard, not pedantry: whitespace or a
    // newline in any field would smuggle extra fields or whole extra lines
    // into the file; a comma, wildcard or negation in the host would trust
    // more than the one server that was actually verified.
    let host = host.to_ascii_lowercase();
    if host.is_empty()
        || host.starts_with(['!', '@', '#'])
        || host
            .chars()
            .any(|c| c.is_ascii_whitespace() || c.is_control() || ",|[]*?".contains(c))
    {
        return Err(bad(format!(
            "refusing to write host {host:?} to known_hosts"
        )));
    }
    if keytype.is_empty()
        || keytype
            .chars()
            .any(|c| c.is_ascii_whitespace() || c.is_control())
    {
        return Err(bad(format!("refusing to write key type {keytype:?}")));
    }
    let blob = B64
        .decode(key_b64.trim())
        .map_err(|e| bad(format!("key is not valid base64: {e}")))?;
    // Same self-consistency rule the parser applies on the way in: the blob
    // names its own type, and it must agree with the type token, or we would
    // be writing a line OpenSSH refuses to read.
    if embedded_type(&blob) != Some(keytype.as_bytes()) {
        return Err(bad(format!(
            "key blob does not describe a {keytype} key — refusing to write it"
        )));
    }

    // One handle for the read-back and the write. O_APPEND makes the write
    // land at the end regardless of the read position, so checking the last
    // byte and appending cannot race ourselves; mode 0600 applies only on
    // creation — an existing file keeps whatever permissions the user chose.
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;

    let len = f.metadata()?.len();
    let mut needs_newline = false;
    if len > 0 {
        f.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        f.read_exact(&mut last)?;
        needs_newline = last[0] != b'\n';
    }

    let spec = hostspec(&host, port);
    let mut line = String::with_capacity(spec.len() + keytype.len() + key_b64.len() + 4);
    if needs_newline {
        line.push('\n');
    }
    line.push_str(&spec);
    line.push(' ');
    line.push_str(keytype);
    line.push(' ');
    line.push_str(key_b64.trim());
    line.push('\n');
    f.write_all(line.as_bytes())
}

/// The string OpenSSH stores and matches for a host+port: bare for port 22,
/// `[host]:port` otherwise, lowercased because `ssh` lowercases names first.
fn hostspec(host: &str, port: u16) -> String {
    let host = host.to_ascii_lowercase();
    if port == 22 {
        host
    } else {
        format!("[{host}]:{port}")
    }
}

enum Parsed {
    Ignore,
    Entry(Entry),
    Malformed,
}

fn parse_line(line: &str) -> Parsed {
    // Trailing CR tolerated (files do get edited on other machines); leading
    // whitespace tolerated because OpenSSH tolerates it.
    let line = line.trim_end_matches('\r');
    let rest = line.trim_start_matches([' ', '\t']);
    if rest.is_empty() || rest.starts_with('#') {
        return Parsed::Ignore;
    }

    let mut fields = rest.split_ascii_whitespace();
    let Some(first) = fields.next() else {
        return Parsed::Ignore;
    };

    // Marker (optional). An *unknown* @marker makes the line malformed rather
    // than being read as a hostname — OpenSSH does the same, and the failure
    // modes differ sharply: skipping is a visible "unknown host", while
    // treating a future marker's line as a plain trusted entry could grant
    // trust the marker was meant to qualify.
    let (marker, hosts_field) = if let Some(m) = first.strip_prefix('@') {
        let marker = match m {
            "revoked" => Marker::Revoked,
            "cert-authority" => Marker::CertAuthority,
            _ => return Parsed::Malformed,
        };
        match fields.next() {
            Some(h) => (Some(marker), h),
            None => return Parsed::Malformed,
        }
    } else {
        (None, first)
    };

    let (Some(keytype), Some(key_b64)) = (fields.next(), fields.next()) else {
        return Parsed::Malformed;
    };
    // Anything after the key is the comment, which "continues to the end of
    // the line, and is not used" (man 8 sshd) — and since we never rewrite
    // lines, not storing it loses nothing.

    let Ok(blob) = B64.decode(key_b64) else {
        return Parsed::Malformed;
    };
    // The blob's leading length-prefixed string names its own type. Requiring
    // it to agree with the type token is exactly OpenSSH's rule, and it is the
    // check that keeps our permissiveness elsewhere honest: a line can only be
    // trusted if the key is what it claims to be.
    if embedded_type(&blob) != Some(keytype.as_bytes()) {
        return Parsed::Malformed;
    }

    let Some(hosts) = parse_hosts(hosts_field) else {
        return Parsed::Malformed;
    };

    Parsed::Entry(Entry {
        marker,
        hosts,
        key: HostKey {
            keytype: keytype.to_owned(),
            key_b64: key_b64.to_owned(),
            blob,
        },
    })
}

fn parse_hosts(field: &str) -> Option<Hosts> {
    if let Some(hashed) = field.strip_prefix('|') {
        // `|1|base64(salt)|base64(hmac)`. Only magic 1 (HMAC-SHA1) has ever
        // been defined; anything else is a format we do not understand, and
        // guessing at it could hide a real entry or invent one.
        let mut parts = hashed.split('|');
        if parts.next() != Some("1") {
            return None;
        }
        let (salt_b64, hash_b64) = (parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        let salt = B64.decode(salt_b64).ok()?;
        let hash = B64.decode(hash_b64).ok()?;
        Some(Hosts::Hashed { salt, hash })
    } else {
        Some(Hosts::Patterns(
            field.split(',').map(str::to_owned).collect(),
        ))
    }
}

fn entry_matches(entry: &Entry, name: &str) -> bool {
    match &entry.hosts {
        Hosts::Patterns(patterns) => match_pattern_list(patterns, name),
        Hosts::Hashed { salt, hash } => {
            // HMAC-SHA1 keyed by the salt, over the host string. Getting this
            // wrong reads as "unknown host" for every `HashKnownHosts yes`
            // user, so the tests pin it to entries `ssh-keygen -H` produced.
            let Ok(mut mac) = Hmac::<Sha1>::new_from_slice(salt) else {
                return false;
            };
            mac.update(name.as_bytes());
            mac.finalize().into_bytes().as_slice() == hash.as_slice()
        }
    }
}

/// OpenSSH `match_pattern_list` semantics: the line matches if any pattern
/// matches, but one matching negation vetoes the whole line — that is what
/// lets `*.example.com,!web.example.com` carve out an exception.
fn match_pattern_list(patterns: &[String], name: &str) -> bool {
    let mut positive = false;
    for p in patterns {
        let (negated, pat) = match p.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, p.as_str()),
        };
        if wildcard_match(&pat.to_ascii_lowercase(), name) {
            if negated {
                return false;
            }
            positive = true;
        }
    }
    positive
}

/// `pub(crate)` so `hosts` can expand `Include` globs with the same matcher
/// ssh uses, rather than a second one that agrees with it only usually.
pub(crate) fn wildcard_match(pattern: &str, name: &str) -> bool {
    wc(pattern.as_bytes(), name.as_bytes())
}

/// `*` any run (including empty), `?` exactly one character — what OpenSSH's
/// match.c matches, written here rather than reached for a glob crate, because
/// that crate's extras (character classes, `**`) would quietly diverge from
/// what `ssh` matches.
///
/// Iterative, remembering only the last `*`. The first version was match.c's
/// recursion transcribed, which tries every split at every `*`: a fuzzer found
/// that a known_hosts line of a few dozen stars against a name it does not
/// match ran for minutes, freezing the connect sheet and the daemon on every
/// host-key check. A later `*` can absorb anything an earlier one could, so
/// retrying only from the last one finds a match whenever there is one, in
/// time proportional to the two lengths multiplied, at worst.
fn wc(pattern: &[u8], s: &[u8]) -> bool {
    let (mut p, mut i) = (0, 0);
    // The last `*` seen, and where in `s` its run currently ends.
    let mut star: Option<(usize, usize)> = None;
    while i < s.len() {
        match pattern.get(p) {
            Some(&b'*') => {
                star = Some((p, i));
                p += 1;
            }
            Some(&c) if c == b'?' || c == s[i] => {
                p += 1;
                i += 1;
            }
            _ => match star {
                // Let the last star take one more character and try again.
                Some((sp, si)) => {
                    p = sp + 1;
                    i = si + 1;
                    star = Some((sp, si + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

/// The type name a key blob claims for itself: a big-endian u32 length, then
/// that many bytes of name, is how every SSH key blob begins.
fn embedded_type(blob: &[u8]) -> Option<&[u8]> {
    let len = u32::from_be_bytes(blob.get(..4)?.try_into().ok()?) as usize;
    blob.get(4..4usize.checked_add(len)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured, not invented: `ssh-keyscan -p 2222 127.0.0.1` against the
    // spike rig (OpenSSH 10.5), and the same line after `ssh-keygen -H`.
    // The fingerprint is what `ssh-keygen -lf` printed for that line.
    const RIG_B64: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIHfiCfR2PLpKVQLZ76JiRHeV4Sas+bCks40J6ihb88r3";
    const RIG_FINGERPRINT: &str = "SHA256:fQTbix048/r0MiPMDZMe7GfJ8F0t+ZmuZU8RIbV8DjE";
    const RIG_HASHED_HOSTS: &str = "|1|unjlZAHPQPkn132sd7FEFKs+szs=|XpS6wuqmHMl9CQ7001h4lnmLN6Y=";

    // A second real ed25519 key (locally generated), for the mismatch case.
    const IMPOSTER_B64: &str =
        "AAAAC3NzaC1lZDI1NTE5AAAAIAbIOoeHGeRSB0VTqTdwEJVAhyAqawqJf/aouwPu9s1n";

    // A real rsa key, its `ssh-keygen -lf` fingerprint, and the hashed hosts
    // field `ssh-keygen -H` produced for it filed under bare `git.internal`.
    const RSA_B64: &str = "AAAAB3NzaC1yc2EAAAADAQABAAABAQC2s7WSrcX+Pa3hu39aR6Yn7L3+3TqqLUa4pCaTMZjL+\
                           PTttAw6ZEh8hduYPseeQd08fe+VVa3Qw/DxBbX7Hg5JaNLj+TUC796N8WxGog4SzK6rjkscRL\
                           oLbShA/hi6Khr1BBBoP6YRRCJOQe/BEbVN6x0ok4WhNINAxddXruwKS5Uemyistlgj+ZTMhGY\
                           oOS/FNoiR1mVq57cRt1dVwJWN6DtnjWNyj2IB3rqRGkjUJi+gO+nIlsVA3s/txEj6675nl/xU\
                           OxloNWxIutJt1vuB7kW5lRMIQT5WS3640ZYzg/nHkBjFJPYI95RoqZ5FPLc/UJ/Vj8WlR05di\
                           B+bkbZV";
    const RSA_FINGERPRINT: &str = "SHA256:77xoe7hgxWMRYONiAGzrTo1rV1xfoNLNwbejaZhswrY";
    const RSA_HASHED_HOSTS: &str = "|1|tFtl/g+1XwN5B45ha5lsAzjYGps=|KxeZRKmZFArzg29+ZTiMkenPGCw=";

    // A real ecdsa key whose base64 carries `=` padding, plus its
    // `ssh-keygen -lf` fingerprint — the padded-decode regression guard.
    const ECDSA_B64: &str = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBP5uAyx8hWbQ/PMOq/\
                             65WPQBhh9zyCGcD6z1w6HxmdAoYp+hQWgocH1sLLtx133PQT2i/d/PA/8VfokPO8CRh3E=";
    const ECDSA_FINGERPRINT: &str = "SHA256:wFaFXC7dnhpcBwA3Al3w5A4MUdhL7BwbYpOOE/mh0WA";

    fn rig_line() -> String {
        format!("[127.0.0.1]:2222 ssh-ed25519 {RIG_B64}")
    }

    #[test]
    fn plain_entry_with_port_round_trips() {
        let kh = KnownHosts::parse(&rig_line());
        let found = kh.lookup("127.0.0.1", 2222);
        assert_eq!(found.trusted.len(), 1);
        assert_eq!(found.trusted[0].keytype, "ssh-ed25519");
        assert_eq!(found.trusted[0].key_b64, RIG_B64);
        assert!(found.revoked.is_empty());
    }

    #[test]
    fn port_is_part_of_identity() {
        // The same address on another port — or the default port — is a
        // different server as far as the file is concerned. Blurring this
        // would show "known host" for a port never verified.
        let kh = KnownHosts::parse(&rig_line());
        assert!(kh.lookup("127.0.0.1", 22).is_unknown());
        assert!(kh.lookup("127.0.0.1", 2223).is_unknown());
        assert!(kh.lookup("10.0.0.1", 2222).is_unknown());
    }

    #[test]
    fn default_port_entries_are_bare_hostnames() {
        let kh = KnownHosts::parse(&format!("example.com ssh-ed25519 {RIG_B64}"));
        assert_eq!(kh.lookup("example.com", 22).trusted.len(), 1);
        assert!(kh.lookup("example.com", 2222).is_unknown());
    }

    #[test]
    fn hostnames_match_case_insensitively() {
        // Verified against ssh-keygen -F: EXAMPLE.COM finds example.com.
        let kh = KnownHosts::parse(&format!("example.com ssh-ed25519 {RIG_B64}"));
        assert_eq!(kh.lookup("EXAMPLE.COM", 22).trusted.len(), 1);
    }

    #[test]
    fn comma_lists_and_comments_after_the_key() {
        let kh = KnownHosts::parse(&format!(
            "web.example.com,192.0.2.10 ssh-ed25519 {RIG_B64} deploy box, added 2026-08\n"
        ));
        assert_eq!(kh.lookup("web.example.com", 22).trusted.len(), 1);
        assert_eq!(kh.lookup("192.0.2.10", 22).trusted.len(), 1);
        // The comment must not have leaked into the stored key.
        assert_eq!(kh.lookup("192.0.2.10", 22).trusted[0].key_b64, RIG_B64);
    }

    /// match.c's recursion, kept only to check the iterative matcher against.
    fn recursive(pattern: &[u8], s: &[u8]) -> bool {
        match pattern.split_first() {
            None => s.is_empty(),
            Some((&b'*', rest)) => (0..=s.len()).any(|i| recursive(rest, &s[i..])),
            Some((&b'?', rest)) => !s.is_empty() && recursive(rest, &s[1..]),
            Some((&c, rest)) => s.first() == Some(&c) && recursive(rest, &s[1..]),
        }
    }

    #[test]
    fn the_matcher_agrees_with_match_c_on_every_short_case() {
        // Every pattern up to five symbols over {a, b, *, ?} against every name
        // up to five symbols over {a, b}: 1,364 patterns by 63 names.
        fn all(alphabet: &[u8], up_to: usize) -> Vec<Vec<u8>> {
            let mut out = vec![Vec::new()];
            let mut last = vec![Vec::new()];
            for _ in 0..up_to {
                last = last
                    .iter()
                    .flat_map(|w| {
                        alphabet.iter().map(move |&c| {
                            let mut w = w.clone();
                            w.push(c);
                            w
                        })
                    })
                    .collect();
                out.extend(last.iter().cloned());
            }
            out
        }
        let names = all(b"ab", 5);
        for pattern in all(b"ab*?", 5) {
            for name in &names {
                assert_eq!(
                    wc(&pattern, name),
                    recursive(&pattern, name),
                    "{:?} against {:?}",
                    String::from_utf8_lossy(&pattern),
                    String::from_utf8_lossy(name)
                );
            }
        }
    }

    #[test]
    fn a_pattern_of_many_stars_is_answered_at_once() {
        // Found by fuzzing: this ran for minutes with the recursive matcher.
        let pattern = format!("{}b", "*".repeat(60));
        let name = "a".repeat(200);
        let started = std::time::Instant::now();
        assert!(!wildcard_match(&pattern, &name));
        let db = KnownHosts::parse(&format!("{pattern} ssh-ed25519 AAAA\n"));
        let _ = db.check(&name, 22, "ssh-ed25519", "AAAA");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn wildcards_and_negation_follow_openssh() {
        // Semantics confirmed against `ssh-keygen -F` on this exact pattern:
        // db.example.com found, web.example.com not.
        let kh = KnownHosts::parse(&format!(
            "*.example.com,!web.example.com ssh-ed25519 {RIG_B64}"
        ));
        assert_eq!(kh.lookup("db.example.com", 22).trusted.len(), 1);
        assert!(kh.lookup("web.example.com", 22).is_unknown());
        // A lone negation grants nothing — there is no positive match.
        let neg_only = KnownHosts::parse(&format!("!web.example.com ssh-ed25519 {RIG_B64}"));
        assert!(neg_only.lookup("db.example.com", 22).is_unknown());
    }

    #[test]
    fn question_mark_matches_exactly_one_character() {
        let kh = KnownHosts::parse(&format!("host?.example.com ssh-ed25519 {RIG_B64}"));
        assert_eq!(kh.lookup("host1.example.com", 22).trusted.len(), 1);
        assert!(kh.lookup("host.example.com", 22).is_unknown());
        assert!(kh.lookup("host10.example.com", 22).is_unknown());
    }

    #[test]
    fn wildcard_patterns_apply_to_bracketed_port_forms() {
        // The pattern is matched against the same `[host]:port` string that a
        // literal entry would carry, so wildcards work across ports too.
        let kh = KnownHosts::parse(&format!("[*.example.com]:2222 ssh-ed25519 {RIG_B64}"));
        assert_eq!(kh.lookup("db.example.com", 2222).trusted.len(), 1);
        assert!(kh.lookup("db.example.com", 22).is_unknown());
    }

    #[test]
    fn hashed_entry_matches_its_host_and_only_its_host() {
        // The hashed hosts field is exactly what `ssh-keygen -H` wrote for
        // `[127.0.0.1]:2222` — if our HMAC disagrees with OpenSSH's, this
        // fails, and that failure is the HashKnownHosts disaster case.
        let kh = KnownHosts::parse(&format!("{RIG_HASHED_HOSTS} ssh-ed25519 {RIG_B64}"));
        let found = kh.lookup("127.0.0.1", 2222);
        assert_eq!(found.trusted.len(), 1);
        assert_eq!(found.trusted[0].fingerprint(), RIG_FINGERPRINT);
        assert!(kh.lookup("127.0.0.1", 22).is_unknown());
        assert!(kh.lookup("127.0.0.2", 2222).is_unknown());
    }

    #[test]
    fn hashed_entry_for_a_bare_hostname() {
        let kh = KnownHosts::parse(&format!("{RSA_HASHED_HOSTS} ssh-rsa {RSA_B64}"));
        let found = kh.lookup("git.internal", 22);
        assert_eq!(found.trusted.len(), 1);
        assert_eq!(found.trusted[0].fingerprint(), RSA_FINGERPRINT);
        assert!(kh.lookup("git.internal", 2222).is_unknown());
    }

    #[test]
    fn fingerprints_agree_with_ssh_keygen() {
        assert_eq!(fingerprint(RIG_B64).as_deref(), Some(RIG_FINGERPRINT));
        assert_eq!(fingerprint(RSA_B64).as_deref(), Some(RSA_FINGERPRINT));
        assert_eq!(fingerprint(ECDSA_B64).as_deref(), Some(ECDSA_FINGERPRINT));
        assert_eq!(fingerprint("not base64!!!"), None);
    }

    #[test]
    fn check_trusted_and_unknown() {
        let kh = KnownHosts::parse(&rig_line());
        assert_eq!(
            kh.check("127.0.0.1", 2222, "ssh-ed25519", RIG_B64),
            KeyCheck::Trusted
        );
        assert_eq!(
            kh.check("elsewhere.net", 22, "ssh-ed25519", RIG_B64),
            KeyCheck::Unknown
        );
    }

    #[test]
    fn check_mismatch_carries_the_expected_key() {
        let kh = KnownHosts::parse(&rig_line());
        match kh.check("127.0.0.1", 2222, "ssh-ed25519", IMPOSTER_B64) {
            KeyCheck::Mismatch { known } => {
                assert_eq!(known.len(), 1);
                assert_eq!(known[0].fingerprint(), RIG_FINGERPRINT);
            }
            other => panic!("expected Mismatch, got {other:?}"),
        }
    }

    #[test]
    fn check_new_key_type_is_not_a_mismatch() {
        // Host known only under rsa; server presents ed25519. OpenSSH calls
        // this a new key with a note, not a changed key — see KeyCheck docs.
        let kh = KnownHosts::parse(&format!("git.internal ssh-rsa {RSA_B64}"));
        match kh.check("git.internal", 22, "ssh-ed25519", RIG_B64) {
            KeyCheck::NewKeyType { known } => assert_eq!(known[0].keytype, "ssh-rsa"),
            other => panic!("expected NewKeyType, got {other:?}"),
        }
    }

    #[test]
    fn revoked_wins_even_over_a_trusted_duplicate() {
        // A stale trusted line for the same key must not soften the
        // revocation — "never accepted" is the marker's contract.
        let text = format!(
            "[127.0.0.1]:2222 ssh-ed25519 {RIG_B64}\n@revoked [127.0.0.1]:2222 ssh-ed25519 {RIG_B64}\n"
        );
        let kh = KnownHosts::parse(&text);
        assert_eq!(
            kh.check("127.0.0.1", 2222, "ssh-ed25519", RIG_B64),
            KeyCheck::Revoked
        );
        let found = kh.lookup("127.0.0.1", 2222);
        assert_eq!(found.revoked.len(), 1);
        assert_eq!(found.trusted.len(), 1);
    }

    #[test]
    fn cert_authority_lines_grant_nothing_for_a_plain_key() {
        // We do not validate certificates, so a CA line must not read as "this
        // exact blob is a trusted host key" — but it is surfaced for the UI.
        let kh = KnownHosts::parse(&format!("@cert-authority *.example.com ssh-rsa {RSA_B64}"));
        assert_eq!(
            kh.check("db.example.com", 22, "ssh-rsa", RSA_B64),
            KeyCheck::Unknown
        );
        assert_eq!(kh.lookup("db.example.com", 22).cert_authorities.len(), 1);
    }

    #[test]
    fn malformed_lines_are_skipped_not_fatal() {
        let text = format!(
            "# fine\n\
             \n\
             onlyonefield\n\
             host ssh-ed25519\n\
             host ssh-ed25519 %%%not-base64%%%\n\
             host ssh-rsa {RIG_B64}\n\
             @nonsense-marker host ssh-ed25519 {RIG_B64}\n\
             |1|bad*salt|bad*hash ssh-ed25519 {RIG_B64}\n\
             |9|dW5rbm93bg==|dW5rbm93bg== ssh-ed25519 {RIG_B64}\n\
             good.example.com ssh-ed25519 {RIG_B64}\n"
        );
        let kh = KnownHosts::parse(&text);
        // Line 6 is the subtle one: the type token says rsa but the blob says
        // ed25519, which OpenSSH rejects — accepting it would trust a line ssh
        // itself cannot read.
        assert_eq!(kh.malformed_lines(), &[3, 4, 5, 6, 7, 8, 9]);
        // The good line still works; one bad line never blinds the file.
        assert_eq!(kh.lookup("good.example.com", 22).trusted.len(), 1);
    }

    #[test]
    fn tolerates_crlf_and_leading_whitespace() {
        let kh = KnownHosts::parse(&format!("  \texample.com ssh-ed25519 {RIG_B64}\r\n"));
        assert_eq!(kh.lookup("example.com", 22).trusted.len(), 1);
        assert!(kh.malformed_lines().is_empty());
    }

    #[test]
    fn load_of_a_missing_file_is_an_empty_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kh = KnownHosts::load(&dir.path().join("known_hosts")).expect("load");
        assert!(kh.lookup("anything", 22).is_unknown());
    }

    #[test]
    fn append_creates_the_file_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("known_hosts");
        append(&path, "127.0.0.1", 2222, "ssh-ed25519", RIG_B64).expect("append");
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let kh = KnownHosts::load(&path).expect("load");
        assert_eq!(
            kh.check("127.0.0.1", 2222, "ssh-ed25519", RIG_B64),
            KeyCheck::Trusted
        );
    }

    #[test]
    fn append_never_disturbs_existing_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("known_hosts");
        // Content with everything worth preserving: a comment, odd spacing, a
        // hashed line — and no trailing newline, the trap case.
        let existing = format!("# hand-written comment\n{RIG_HASHED_HOSTS} ssh-ed25519 {RIG_B64}");
        std::fs::write(&path, &existing).expect("seed");
        append(&path, "git.internal", 22, "ssh-rsa", RSA_B64).expect("append");
        let after = std::fs::read_to_string(&path).expect("read back");
        // Byte-for-byte prefix: append-only means the old content is not
        // rewritten, reordered, or reformatted in any way.
        assert!(after.starts_with(&existing));
        assert_eq!(
            &after[existing.len()..],
            &format!("\ngit.internal ssh-rsa {RSA_B64}\n")
        );
        // And both the old and new entries survive a reparse — the dangling
        // last line was healed, not spliced into.
        let kh = KnownHosts::parse(&after);
        assert_eq!(kh.lookup("127.0.0.1", 2222).trusted.len(), 1);
        assert_eq!(kh.lookup("git.internal", 22).trusted.len(), 1);
        assert!(kh.malformed_lines().is_empty());
    }

    #[test]
    fn append_rejects_fields_that_would_corrupt_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("known_hosts");
        // Newline in the host: a classic injection that would add a second,
        // attacker-chosen trusted line.
        let evil_host = format!("ok.example.com ssh-ed25519 {RIG_B64}\nevil.example.com");
        assert!(append(&path, &evil_host, 22, "ssh-ed25519", RIG_B64).is_err());
        assert!(append(&path, "*.example.com", 22, "ssh-ed25519", RIG_B64).is_err());
        assert!(append(&path, "host", 22, "ssh ed25519", RIG_B64).is_err());
        assert!(append(&path, "host", 22, "ssh-ed25519", "!!!").is_err());
        // Type token and blob disagreeing is refused too, same as on parse.
        assert!(append(&path, "host", 22, "ssh-rsa", RIG_B64).is_err());
        // Nothing was created by any of the rejected attempts that decoded
        // fields; the file may exist from the open, but must hold no entries.
        if let Ok(kh) = KnownHosts::load(&path) {
            assert!(kh.lookup("host", 22).is_unknown());
            assert!(kh.lookup("evil.example.com", 22).is_unknown());
        }
    }

    #[test]
    fn padded_and_unpadded_base64_both_parse() {
        // Real ecdsa entries end in `=`; some third-party tools strip it.
        let padded = format!("ec.example.com ecdsa-sha2-nistp256 {ECDSA_B64}");
        let unpadded = format!(
            "ec.example.com ecdsa-sha2-nistp256 {}",
            ECDSA_B64.trim_end_matches('=')
        );
        for text in [padded, unpadded] {
            let kh = KnownHosts::parse(&text);
            let found = kh.lookup("ec.example.com", 22);
            assert_eq!(found.trusted.len(), 1, "failed on: {text}");
            assert_eq!(found.trusted[0].fingerprint(), ECDSA_FINGERPRINT);
        }
    }
}
