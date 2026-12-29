// SPDX-License-Identifier: GPL-3.0-or-later

//! Authenticating with a key that exists **only** inside an `ssh-agent`.
//!
//! Agent support needs no code — we spawn the system `ssh`, which inherits our
//! environment and finds `$SSH_AUTH_SOCK` by itself. That is the point, and it
//! is precisely why it needs a test: there is nothing in `src/` to break, so the
//! thing that would break it is somebody deciding to spawn `ssh` with a cleaned
//! environment for tidiness, and finding out from a user.
//!
//! The proof is arranged so it cannot pass for the wrong reason: the private key
//! is generated, added to a private agent, and then **deleted from disk**. No
//! file on the machine can authenticate this connection. If it succeeds, the
//! agent did it. The negative half — the same connection with no agent in the
//! environment — is asserted too, because a test that only shows success cannot
//! tell you whether the agent was involved at all.
//!
//! Skips, passing, when the rig or `ssh-agent` is absent, matching `rig.rs`.

use owlery_transport::{SystemSsh, Target, Transport};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

struct Fixture {
    /// Config naming a host with no usable `IdentityFile`, so the agent is the
    /// only way in.
    ssh_config: PathBuf,
    agent_sock: PathBuf,
    sandbox: String,
    /// Kept so the agent is killed and the temp directory removed on drop.
    agent: std::process::Child,
    _dir: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.agent.kill();
        let _ = self.agent.wait();
        // Take the test key back out of the rig's authorized_keys. It would be
        // inert either way — the private half is gone — but a fixture that
        // grows the file every run is one that eventually explains a confusing
        // failure to somebody.
        if let Ok(pubkey) = std::fs::read_to_string(self._dir.path().join("agentkey.pub")) {
            let authorized = rig_dir().join("authorized_keys");
            if let Ok(existing) = std::fs::read_to_string(&authorized) {
                let cleaned: String = existing
                    .lines()
                    .filter(|l| l.trim() != pubkey.trim())
                    .map(|l| format!("{l}\n"))
                    .collect();
                let _ = std::fs::write(&authorized, cleaned);
            }
        }
    }
}

fn rig_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spike/rig")
}

fn have(tool: &str) -> bool {
    Command::new(tool).arg("-h").output().is_ok_and(|_| true)
}

fn fixture() -> Option<Fixture> {
    let rig = rig_dir();
    let sandbox = rig.join("sandbox/releases");
    if !rig.join("ssh_config").exists() || !sandbox.is_dir() {
        eprintln!("SKIP: rig not set up — run ./spike/rig/setup.sh");
        return None;
    }
    if TcpStream::connect_timeout(
        &"127.0.0.1:2222".parse().expect("loopback"),
        Duration::from_millis(500),
    )
    .is_err()
    {
        eprintln!("SKIP: nothing listening on 127.0.0.1:2222");
        return None;
    }
    if !have("ssh-agent") || !have("ssh-add") {
        eprintln!("SKIP: ssh-agent/ssh-add not available");
        return None;
    }

    let dir = tempfile::tempdir().ok()?;
    let agent_sock = dir.path().join("agent.sock");
    let agent = Command::new("ssh-agent")
        .args(["-D", "-a"])
        .arg(&agent_sock)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // `-D` is foreground, so the socket appears a moment after the spawn.
    for _ in 0..50 {
        if agent_sock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let key = dir.path().join("agentkey");
    let generated = Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "owlery-agent-test",
            "-f",
        ])
        .arg(&key)
        .status()
        .ok()?
        .success();
    if !generated {
        eprintln!("SKIP: could not generate a key");
        return None;
    }

    let pubkey = std::fs::read_to_string(key.with_extension("pub")).ok()?;
    let authorized = rig.join("authorized_keys");
    let existing = std::fs::read_to_string(&authorized).unwrap_or_default();
    if !existing.contains(pubkey.trim()) {
        std::fs::write(&authorized, format!("{existing}{pubkey}")).ok()?;
    }

    let added = Command::new("ssh-add")
        .arg(&key)
        .env("SSH_AUTH_SOCK", &agent_sock)
        .status()
        .ok()?
        .success();
    if !added {
        eprintln!("SKIP: ssh-add refused the key");
        return None;
    }

    // The load-bearing line. From here the only copy of this private key is
    // inside the agent's memory, so a connection that succeeds cannot have read
    // it off disk.
    std::fs::remove_file(&key).ok()?;

    let ssh_config = dir.path().join("ssh_config");
    std::fs::write(
        &ssh_config,
        format!(
            "Host agentonly\n\
             \x20   HostName 127.0.0.1\n\
             \x20   Port 2222\n\
             \x20   User {}\n\
             \x20   IdentityFile none\n\
             \x20   UserKnownHostsFile {}\n\
             \x20   StrictHostKeyChecking accept-new\n",
            std::env::var("USER").unwrap_or_default(),
            rig.join("known_hosts").display(),
        ),
    )
    .ok()?;

    Some(Fixture {
        ssh_config,
        agent_sock,
        sandbox: sandbox.canonicalize().ok()?.to_string_lossy().into_owned(),
        agent,
        _dir: dir,
    })
}

fn target(f: &Fixture) -> Target {
    Target {
        host: "agentonly".to_owned(),
        config_file: Some(f.ssh_config.clone()),
    }
}

/// These set a process-wide environment variable, so they are one test rather
/// than two that could run concurrently and read each other's `SSH_AUTH_SOCK`.
#[tokio::test]
async fn a_key_that_lives_only_in_the_agent_still_authenticates() {
    let Some(f) = fixture() else { return };

    // Without the agent: the key is nowhere on disk, so this must fail. If it
    // passed, the test below would be proving nothing.
    std::env::remove_var("SSH_AUTH_SOCK");
    let denied = SystemSsh::connect(&target(&f)).await;
    assert!(
        denied.is_err(),
        "with no agent and no key file, this connection must not succeed — \
         otherwise the positive case says nothing about the agent"
    );

    // With it: same host, same config, same absent key file.
    std::env::set_var("SSH_AUTH_SOCK", &f.agent_sock);
    let mut ssh = SystemSsh::connect(&target(&f))
        .await
        .expect("the agent holds the only copy of this key, and ssh should use it");
    let entries = ssh
        .list_dir(&f.sandbox)
        .await
        .expect("list the sandbox over the agent-authenticated session");
    assert!(
        entries.iter().any(|e| e.name == "app.js"),
        "the session should be usable, not merely established: {entries:?}"
    );
    std::env::remove_var("SSH_AUTH_SOCK");
}
