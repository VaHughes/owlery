// SPDX-License-Identifier: GPL-3.0-or-later

//! The host-key probe, against the real rig.
//!
//! The property under test is not just "we got a key" but *how*: the probe must
//! reach the server through whatever the user configured, and must not offer a
//! credential while doing it.

use owlery_testkit::rig;
use owlery_transport::{hostkey, Target};
use std::path::Path;

fn target(config: &Path, host: &str) -> Target {
    Target {
        host: host.to_owned(),
        config_file: Some(config.to_path_buf()),
    }
}

/// The rig's own public key, as the fixture generated it.
fn rig_hostkey(r: &rig::Rig) -> (String, String) {
    let pubkey = std::fs::read_to_string(r.dir.join("hostkey.pub")).unwrap();
    let mut parts = pubkey.split_whitespace();
    (
        parts.next().unwrap().to_owned(),
        parts.next().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn the_probe_returns_the_servers_actual_host_key() {
    let Some(r) = rig::find() else { return };
    let config = r.dir.join("ssh_config");
    let (keytype, key_b64) = rig_hostkey(&r);

    let offered = hostkey::probe(&target(&config, "spike-direct"))
        .await
        .expect("probe should reach the rig");

    assert_eq!(offered.keytype, keytype);
    assert_eq!(
        offered.key_b64, key_b64,
        "the probe must report the key the server actually holds"
    );
    // Recorded under the name ssh itself uses, so an accepted key lands where ssh
    // will look for it next time.
    assert_eq!(offered.host_entry, "[127.0.0.1]:2222");
}

#[tokio::test]
async fn the_probe_works_through_a_proxyjump() {
    let Some(r) = rig::find() else { return };
    let config = r.dir.join("ssh_config");
    let (_, key_b64) = rig_hostkey(&r);

    // This is the case that rules out ssh-keyscan: it speaks to a host and port
    // directly and cannot traverse a jump host, so a client built on it would
    // silently fail to verify exactly the hosts a sysadmin cares most about.
    let offered = hostkey::probe(&target(&config, "spike-behind-jump"))
        .await
        .expect("probe should reach a host behind a jump");
    assert_eq!(offered.key_b64, key_b64);
}

#[tokio::test]
async fn an_unreachable_host_is_an_error_not_a_silent_empty_result() {
    let Some(r) = rig::find() else { return };
    let config = r.dir.join("ssh_config");
    let err = hostkey::probe(&target(&config, "no-such-alias-anywhere"))
        .await
        .expect_err("an unknown alias cannot be probed");
    // The detail lives in the source, not the top line — `Connect`'s Display is
    // only ever "could not connect to <host>". Callers have to walk the chain to
    // show anything actionable, so the test walks it too rather than asserting on
    // a summary that could never carry the reason.
    let mut chain = vec![err.to_string()];
    let mut cur = std::error::Error::source(&err);
    while let Some(c) = cur {
        chain.push(c.to_string());
        cur = c.source();
    }
    let text = chain.join(" | ");
    assert!(
        text.contains("could not read the host key"),
        "the reason must survive into the source chain, got: {text}"
    );
}

#[tokio::test]
async fn known_hosts_path_follows_the_config_rather_than_assuming() {
    let Some(r) = rig::find() else { return };
    let config = r.dir.join("ssh_config");
    let found = hostkey::known_hosts_path(&target(&config, "spike-direct"))
        .await
        .expect("ssh -G should report a known_hosts path");
    // The rig sets UserKnownHostsFile explicitly; assuming ~/.ssh/known_hosts
    // would both miss it and risk writing to the developer's real file.
    assert_eq!(found, r.dir.join("known_hosts"));
}

// ---- the whole first-connect / alarm flow, against the real rig ----------

use owlery_transport::hostkey::Trust;

/// An ssh_config for the rig with an empty known_hosts of our own, so the flow
/// starts from "never seen this host" without touching the rig's real file.
fn config_with_blank_known_hosts(r: &rig::Rig, dir: &Path) -> std::path::PathBuf {
    let kh = dir.join("known_hosts");
    std::fs::write(&kh, "").unwrap();
    let cfg = dir.join("ssh_config");
    std::fs::write(
        &cfg,
        format!(
            "Host rig\n    HostName 127.0.0.1\n    Port {}\n    User {}\n    \
             IdentityFile {}\n    IdentitiesOnly yes\n    UserKnownHostsFile {}\n",
            rig::RIG_PORT,
            std::env::var("USER").unwrap_or_else(|_| "root".into()),
            r.dir.join("id_spike").display(),
            kh.display(),
        ),
    )
    .unwrap();
    cfg
}

#[tokio::test]
async fn first_connect_reports_unknown_then_trusted_once_accepted() {
    let Some(r) = rig::find() else { return };
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_blank_known_hosts(&r, dir.path());
    let t = target(&cfg, "rig");

    // 1. Never seen. This is the first-connect prompt in the design, and the
    //    fingerprint here is the string the user compares against.
    let verdict = hostkey::verify(&t).await.expect("verify");
    let offered = match &verdict {
        Trust::Unknown {
            offered,
            fingerprint,
        } => {
            assert!(
                fingerprint.starts_with("SHA256:"),
                "the prompt shows a SHA256 fingerprint, got {fingerprint}"
            );
            offered.clone()
        }
        other => panic!("a host with an empty known_hosts must be Unknown, got {other:?}"),
    };

    // 2. The user accepts.
    hostkey::trust(&t, &offered).await.expect("trust");

    // 3. Now it is known, and nothing asks again — the "verify the same server
    //    five times" complaint about other clients is exactly this going wrong.
    assert_eq!(
        hostkey::verify(&t).await.expect("re-verify"),
        Trust::Trusted
    );
}

/// A key for the rig's host that is not the rig's, in `file`.
fn trust_an_impostor(r: &rig::Rig, file: &Path) {
    let pubkey = std::fs::read_to_string(r.dir.join("hostkey.pub")).unwrap();
    let keytype = pubkey.split_whitespace().next().unwrap().to_owned();
    let impostor = "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    owlery_transport::known_hosts::append(file, "127.0.0.1", rig::RIG_PORT, &keytype, impostor)
        .unwrap();
}

/// The verdict OpenSSH reaches reads every file it is configured with, user and
/// system alike, as one set. Owlery read only the first user file, so a key
/// pinned anywhere else (an organisation's `/etc/ssh/ssh_known_hosts`, a
/// `known_hosts2`) made a changed key look like a first connection: the plain
/// accept dialog instead of the alarm, and one click appended the impostor,
/// after which ssh, finding it in the user file, connected.
#[tokio::test]
async fn a_key_pinned_in_the_global_file_raises_the_alarm_too() {
    let Some(r) = rig::find() else { return };
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_blank_known_hosts(&r, dir.path());
    let global = dir.path().join("ssh_known_hosts");
    std::fs::write(&global, "").unwrap();
    trust_an_impostor(&r, &global);
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str(&format!("    GlobalKnownHostsFile {}\n", global.display()));
    std::fs::write(&cfg, text).unwrap();

    let verdict = hostkey::verify(&target(&cfg, "rig")).await.expect("verify");
    assert!(matches!(verdict, Trust::Changed { .. }), "{verdict:?}");
}

#[tokio::test]
async fn a_key_pinned_in_a_second_user_file_raises_the_alarm_too() {
    let Some(r) = rig::find() else { return };
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_blank_known_hosts(&r, dir.path());
    let second = dir.path().join("known_hosts2");
    std::fs::write(&second, "").unwrap();
    trust_an_impostor(&r, &second);
    let first = dir.path().join("known_hosts");
    let text = std::fs::read_to_string(&cfg).unwrap().replace(
        &format!("UserKnownHostsFile {}", first.display()),
        &format!(
            "UserKnownHostsFile {} {}",
            first.display(),
            second.display()
        ),
    );
    std::fs::write(&cfg, text).unwrap();

    let verdict = hostkey::verify(&target(&cfg, "rig")).await.expect("verify");
    assert!(matches!(verdict, Trust::Changed { .. }), "{verdict:?}");
    // And accepting is still written to the first file, the one ssh writes to.
    assert_eq!(
        hostkey::known_hosts_path(&target(&cfg, "rig")).await,
        Some(first)
    );
}

#[tokio::test]
async fn a_swapped_host_key_raises_the_alarm_rather_than_connecting() {
    let Some(r) = rig::find() else { return };
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_blank_known_hosts(&r, dir.path());
    let t = target(&cfg, "rig");

    // Trust a *different* key for this host — what a rebuilt server, or an
    // interception, looks like from the client's side.
    let (keytype, _) = {
        let pubkey = std::fs::read_to_string(r.dir.join("hostkey.pub")).unwrap();
        let mut p = pubkey.split_whitespace();
        (p.next().unwrap().to_owned(), p.next().unwrap().to_owned())
    };
    let impostor = "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    owlery_transport::known_hosts::append(
        &dir.path().join("known_hosts"),
        "127.0.0.1",
        rig::RIG_PORT,
        &keytype,
        impostor,
    )
    .unwrap();

    match hostkey::verify(&t).await.expect("verify") {
        Trust::Changed {
            fingerprint, known, ..
        } => {
            // The alarm shows both sides, so both have to be in the verdict.
            assert!(fingerprint.starts_with("SHA256:"));
            assert!(
                !known.is_empty(),
                "the alarm needs the key we previously trusted"
            );
            assert_ne!(
                known[0].fingerprint(),
                fingerprint,
                "the two fingerprints shown must actually differ"
            );
        }
        other => panic!("a changed key must raise Changed, got {other:?}"),
    }
}

#[tokio::test]
async fn trusting_is_append_only_and_leaves_other_entries_alone() {
    let Some(r) = rig::find() else { return };
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_blank_known_hosts(&r, dir.path());
    let kh = dir.path().join("known_hosts");

    // Somebody else's entry, which Owlery has no business touching.
    let existing = "someone.else.test ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n";
    std::fs::write(&kh, existing).unwrap();

    let t = target(&cfg, "rig");
    let Trust::Unknown { offered, .. } = hostkey::verify(&t).await.expect("verify") else {
        panic!("expected Unknown");
    };
    hostkey::trust(&t, &offered).await.expect("trust");

    let after = std::fs::read_to_string(&kh).unwrap();
    assert!(
        after.starts_with(existing),
        "the existing entry must survive byte-for-byte; got:\n{after}"
    );
    assert!(
        after.contains(&offered.key_b64),
        "our entry should be appended"
    );
}
