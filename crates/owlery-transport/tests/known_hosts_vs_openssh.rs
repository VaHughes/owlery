// SPDX-License-Identifier: GPL-3.0-or-later

//! Cross-checks the `known_hosts` implementation against OpenSSH itself, using
//! material generated fresh at test time.
//!
//! The unit tests use captured fixtures, which is right for speed and for pinning
//! known-good bytes. But a fixture and the code that reads it can be wrong the
//! same way — the fixture was, after all, chosen by whoever wrote the parser. So
//! this suite asks `ssh-keygen` to produce new keys and a new hashed file on every
//! run, and holds our answers against OpenSSH's. If the two ever disagree,
//! OpenSSH is right by definition: it is the file's owner, and other tools on the
//! user's machine read it.

use owlery_transport::known_hosts::{self, KeyCheck, KnownHosts};
use std::path::Path;
use std::process::Command;

fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("-h")
        .output()
        .map(|_| true)
        .unwrap_or(false)
}

/// Generate a throwaway key pair and return its `keytype base64` public half.
fn fresh_key(dir: &Path, kind: &str, name: &str) -> (String, String) {
    let path = dir.join(name);
    let ok = Command::new("ssh-keygen")
        .args(["-q", "-t", kind, "-N", "", "-C", "owlery-test", "-f"])
        .arg(&path)
        .status()
        .expect("ssh-keygen runs")
        .success();
    assert!(ok, "ssh-keygen failed for {kind}");
    let pubkey = std::fs::read_to_string(path.with_extension("pub")).unwrap();
    let mut parts = pubkey.split_whitespace();
    (
        parts.next().unwrap().to_owned(),
        parts.next().unwrap().to_owned(),
    )
}

/// What `ssh-keygen -lf` says a key's fingerprint is.
fn openssh_fingerprint(dir: &Path, keytype: &str, key_b64: &str) -> String {
    let f = dir.join("one.pub");
    std::fs::write(&f, format!("{keytype} {key_b64} x\n")).unwrap();
    let out = Command::new("ssh-keygen")
        .arg("-lf")
        .arg(&f)
        .output()
        .expect("ssh-keygen -lf");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .nth(1)
        .expect("fingerprint field")
        .to_owned()
}

#[test]
fn our_fingerprints_match_ssh_keygen_for_freshly_made_keys() {
    if !have("ssh-keygen") {
        eprintln!("SKIP: ssh-keygen not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // Three algorithms, because the base64 blob and its length differ enough
    // between them to catch an off-by-one in decoding.
    for (i, kind) in ["ed25519", "rsa", "ecdsa"].iter().enumerate() {
        let (keytype, key_b64) = fresh_key(dir.path(), kind, &format!("k{i}"));
        let theirs = openssh_fingerprint(dir.path(), &keytype, &key_b64);
        let ours = known_hosts::fingerprint(&key_b64).expect("we should parse our own keys");
        assert_eq!(
            ours, theirs,
            "fingerprint disagreement on {kind}: ours {ours}, ssh-keygen {theirs}"
        );
    }
}

#[test]
fn we_can_read_a_file_that_ssh_keygen_hashed() {
    if !have("ssh-keygen") {
        eprintln!("SKIP: ssh-keygen not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (keytype, key_b64) = fresh_key(dir.path(), "ed25519", "hk");

    // A plain file with a default-port host and a non-default-port host...
    let kh = dir.path().join("known_hosts");
    std::fs::write(
        &kh,
        format!("example.test {keytype} {key_b64}\n[other.test]:2222 {keytype} {key_b64}\n"),
    )
    .unwrap();

    // ...then let OpenSSH hash it, which is what HashKnownHosts yes produces.
    let ok = Command::new("ssh-keygen")
        .arg("-H")
        .arg("-f")
        .arg(&kh)
        .output()
        .expect("ssh-keygen -H")
        .status
        .success();
    assert!(ok, "ssh-keygen -H failed");

    let body = std::fs::read_to_string(&kh).unwrap();
    assert!(
        body.contains("|1|"),
        "expected hashed entries, got:\n{body}"
    );

    // Reading a hashed file is the highest-stakes part of this module: a client
    // that cannot match hashed entries reports a perfectly trusted host as
    // unknown, which means showing the host-key alarm to someone who is safe —
    // and training them to click through it.
    let db = KnownHosts::load(&kh).unwrap();
    assert_eq!(
        db.check("example.test", 22, &keytype, &key_b64),
        KeyCheck::Trusted,
        "hashed default-port entry should match"
    );
    assert_eq!(
        db.check("other.test", 2222, &keytype, &key_b64),
        KeyCheck::Trusted,
        "hashed [host]:port entry should match"
    );
    // And a host that is genuinely absent must still read as unknown, so the
    // matcher is not simply saying yes to everything.
    assert!(matches!(
        db.check("nowhere.test", 22, &keytype, &key_b64),
        KeyCheck::Unknown
    ));
}

#[test]
fn a_changed_key_is_a_mismatch_not_a_silent_pass() {
    if !have("ssh-keygen") {
        eprintln!("SKIP: ssh-keygen not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (keytype, trusted) = fresh_key(dir.path(), "ed25519", "good");
    let (_, impostor) = fresh_key(dir.path(), "ed25519", "evil");

    let kh = dir.path().join("known_hosts");
    std::fs::write(&kh, format!("host.test {keytype} {trusted}\n")).unwrap();
    let db = KnownHosts::load(&kh).unwrap();

    match db.check("host.test", 22, &keytype, &impostor) {
        KeyCheck::Mismatch { known } => {
            // The alarm shows both fingerprints side by side, so the known key has
            // to come back with the verdict rather than be looked up again later.
            assert!(!known.is_empty(), "the mismatch must carry what we trusted");
        }
        other => panic!("a different key must be a mismatch, got {other:?}"),
    }
}

#[test]
fn appending_leaves_a_file_openssh_still_understands() {
    if !have("ssh-keygen") {
        eprintln!("SKIP: ssh-keygen not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (keytype, key_b64) = fresh_key(dir.path(), "ed25519", "app");
    let kh = dir.path().join("known_hosts");

    known_hosts::append(&kh, "added.test", 2222, &keytype, &key_b64).unwrap();

    // ssh-keygen -F is OpenSSH's own "do you know this host" query. If it finds
    // the entry we wrote, the file is genuinely compatible rather than merely
    // readable by us.
    let out = Command::new("ssh-keygen")
        .arg("-F")
        .arg("[added.test]:2222")
        .arg("-f")
        .arg(&kh)
        .output()
        .expect("ssh-keygen -F");
    let found = String::from_utf8_lossy(&out.stdout);
    assert!(
        found.contains(&key_b64),
        "OpenSSH could not find the entry we appended. File was:\n{}",
        std::fs::read_to_string(&kh).unwrap()
    );
}
