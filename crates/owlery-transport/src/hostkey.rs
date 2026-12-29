// SPDX-License-Identifier: GPL-3.0-or-later

//! Asking a server which host key it presents, before trusting it with anything.
//!
//! The host-key alarm makes a specific promise: *"Nothing has
//! been sent to this server. Owlery stopped before offering your username, key,
//! or password."* That promise constrains how the key is fetched — it has to
//! happen before authentication, not as a side effect of a failed login.
//!
//! The obvious tool is `ssh-keyscan`, and it is the wrong one: it speaks to a
//! host and port directly, so it cannot traverse a `ProxyJump`, and it ignores
//! `ssh_config` entirely. For a client whose whole pitch is honouring the user's
//! real SSH world, a verification path that quietly does not work for jump hosts
//! is worse than no path at all.
//!
//! Instead we run `ssh` itself with `PreferredAuthentications=none`, pointed at a
//! throwaway `known_hosts`. ssh performs the full connection — aliases,
//! `ProxyJump`, ports, everything the user configured — records the host key, and
//! then fails to authenticate because it has no method it is willing to offer.
//! We read the key it recorded. No credential is ever sent.

use crate::{Target, TransportError};
use std::path::{Path, PathBuf};

/// The longest a probe or an `ssh -G` may take before it is given up on.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// A host key exactly as OpenSSH writes it: the algorithm name and the base64
/// blob. Kept as strings because the only things we do with it are compare it
/// and write it back into `known_hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedKey {
    pub keytype: String,
    pub key_b64: String,
    /// The `[host]:port` (or bare host) string ssh used as the key's name. Kept
    /// so an accepted key is recorded under the same name ssh would use — a
    /// mismatch here is how a client ends up re-asking about a host it already
    /// trusts.
    pub host_entry: String,
}

/// Connect far enough to learn the host key, and no further.
pub async fn probe(target: &Target) -> Result<OfferedKey, TransportError> {
    crate::system_ssh::check_host(&target.host)?;
    let scratch = scratch_path();
    let kh = scratch.join("known_hosts");
    std::fs::create_dir_all(&scratch).map_err(|e| TransportError::Connect {
        host: target.host.clone(),
        source: e.into(),
    })?;
    // Whatever happens below, do not leave the scratch directory behind.
    let _cleanup = Cleanup(scratch.clone());

    let mut cmd = tokio::process::Command::new("ssh");
    crate::ssh_config::apply(&mut cmd, target.config_file.as_deref());
    cmd.arg("-o")
        .arg("StrictHostKeyChecking=accept-new")
        .arg("-o")
        .arg(format!("UserKnownHostsFile={}", kh.display()))
        // The system list too. The probe exists to *capture* the key, and the
        // verdict is reached afterwards over every file ssh reads
        // (`known_hosts_files`). Inheriting the system list made a key pinned
        // there that no longer matched fail the probe itself, with ssh's warning
        // text as an error, instead of reaching the typed-confirmation alarm.
        .arg("-o")
        .arg("GlobalKnownHostsFile=/dev/null")
        // Never prompt: this runs behind a UI, and a hidden password prompt on a
        // background process is a hang with no explanation.
        .arg("-o")
        .arg("BatchMode=yes")
        // The load-bearing option. ssh offers no authentication method at all, so
        // the connection reaches host-key verification and stops.
        .arg("-o")
        .arg("PreferredAuthentications=none")
        .arg("-o")
        .arg("ConnectTimeout=10")
        // The line ssh records must be the plain `host` or `[host]:port` the
        // verdict below looks up. A config with `HashKnownHosts yes` made it a
        // hash and `CheckHostIP yes` added `,address`; either way every host
        // read as never seen, so a changed key got the first-connect sheet
        // rather than the alarm (2026-12-09). Only this scratch file is
        // written this way; the user's own setting governs their files.
        .arg("-o")
        .arg("HashKnownHosts=no")
        .arg("-o")
        .arg("CheckHostIP=no")
        // `--`: the host is never an option, whatever a bookmark says.
        .arg("--")
        .arg(&target.host)
        .arg("true")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true);

    // `ConnectTimeout` covers the TCP connect, not a jump host stalling in key
    // exchange or a config's `Match exec` that never returns; the window's
    // "Checking the host key…" waited for ever on those.
    let out = match tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await {
        Ok(out) => out.map_err(|e| TransportError::Connect {
            host: target.host.clone(),
            source: e.into(),
        })?,
        Err(_) => {
            return Err(TransportError::Connect {
                host: target.host.clone(),
                source: format!(
                    "ssh did not reach the host key within {}s",
                    PROBE_TIMEOUT.as_secs()
                )
                .into(),
            })
        }
    };

    // The command is *expected* to fail — authentication was refused by design.
    // What matters is whether it got far enough to record a key.
    let recorded = std::fs::read_to_string(&kh).unwrap_or_default();
    parse_recorded(&recorded).ok_or_else(|| TransportError::Connect {
        host: target.host.clone(),
        source: format!(
            "could not read the host key: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into(),
    })
}

/// Pull the first real entry out of a `known_hosts` ssh just wrote.
///
/// ssh writes comment lines and may record more than one key; the first entry is
/// the one it actually verified against.
fn parse_recorded(body: &str) -> Option<OfferedKey> {
    body.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let host_entry = parts.next()?.to_owned();
            let keytype = parts.next()?.to_owned();
            let key_b64 = parts.next()?.to_owned();
            // A marker line (@revoked, @cert-authority) shifts the fields along;
            // ssh does not write those here, and guessing would be worse than
            // declining to parse it.
            if host_entry.starts_with('@') {
                return None;
            }
            Some(OfferedKey {
                keytype,
                key_b64,
                host_entry,
            })
        })
}

fn scratch_path() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(format!(
        "owlery-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ))
}

struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Where ssh would look for `known_hosts` given this target.
///
/// Honours `UserKnownHostsFile` from the config rather than assuming
/// `~/.ssh/known_hosts`, because a user who has moved it means it. This is the
/// file a newly accepted key is **written** to. What ssh *reads* is wider:
/// [`known_hosts_files`].
pub async fn known_hosts_path(target: &Target) -> Option<PathBuf> {
    // The option can hold several paths; the first is the one written to.
    resolved_files(target, "userknownhostsfile")
        .await
        .into_iter()
        .next()
}

/// Every file ssh reads host keys from for this target, user files first.
///
/// All of `UserKnownHostsFile` and all of `GlobalKnownHostsFile`, which
/// OpenSSH loads into one set before deciding. The verdict has to be reached
/// over the same set. Reading only the first user file let a key pinned in
/// `/etc/ssh/ssh_known_hosts` or `~/.ssh/known_hosts2` count for nothing, so a
/// changed key there looked like a first connection, and accepting it put the
/// impostor where ssh would then find it and connect.
pub async fn known_hosts_files(target: &Target) -> Vec<PathBuf> {
    let mut files = resolved_files(target, "userknownhostsfile").await;
    files.extend(resolved_files(target, "globalknownhostsfile").await);
    files
}

/// Every file in [`known_hosts_files`], read as one set. `None` when none of
/// them could be read, which on a first run is all of them.
async fn read_all(target: &Target) -> Option<KnownHosts> {
    let mut all = String::new();
    let mut any = false;
    for file in known_hosts_files(target).await {
        if let Ok(text) = std::fs::read_to_string(&file) {
            all.push_str(&text);
            all.push('\n');
            any = true;
        }
    }
    any.then(|| KnownHosts::parse(&all))
}

/// The paths `ssh -G` resolves `option` to for this target.
async fn resolved_files(target: &Target, option: &str) -> Vec<PathBuf> {
    let mut cmd = tokio::process::Command::new("ssh");
    crate::ssh_config::apply(&mut cmd, target.config_file.as_deref());
    // `ssh -G` prints the fully resolved configuration without connecting.
    cmd.arg("-G")
        .arg("--")
        .arg(&target.host)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let Ok(Ok(out)) = tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let prefix = format!("{option} ");
    text.lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .map(|paths| {
            paths
                .split_whitespace()
                // `none` is how ssh -G prints a deliberately empty list.
                .filter(|p| *p != "none")
                .map(|p| PathBuf::from(expand_tilde(p)))
                .collect()
        })
        .unwrap_or_default()
}

fn expand_tilde(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => match std::env::var_os("HOME") {
            Some(home) => Path::new(&home).join(rest).to_string_lossy().into_owned(),
            None => p.to_owned(),
        },
        None => p.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_entry_ssh_recorded() {
        let body = "# 127.0.0.1:2222 SSH-2.0-OpenSSH_10.5\n\
                    [127.0.0.1]:2222 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHfi\n";
        let k = parse_recorded(body).expect("one entry");
        assert_eq!(k.keytype, "ssh-ed25519");
        assert_eq!(k.host_entry, "[127.0.0.1]:2222");
        assert_eq!(k.key_b64, "AAAAC3NzaC1lZDI1NTE5AAAAIHfi");
    }

    #[test]
    fn an_empty_or_comment_only_file_yields_nothing() {
        assert!(parse_recorded("").is_none());
        assert!(parse_recorded("# nothing here\n\n").is_none());
    }

    #[test]
    fn a_marker_line_is_declined_rather_than_misread() {
        // Shifted fields would otherwise be parsed as a key of type "[h]:22".
        assert!(parse_recorded("@revoked [h]:22 ssh-ed25519 AAAA\n").is_none());
    }

    #[test]
    fn tilde_expands_from_home() {
        let mut env = crate::TestEnv::lock();
        env.save("HOME");
        std::env::set_var("HOME", "/home/someone");
        assert_eq!(
            expand_tilde("~/.ssh/known_hosts"),
            "/home/someone/.ssh/known_hosts"
        );
        assert_eq!(expand_tilde("/etc/ssh/known_hosts"), "/etc/ssh/known_hosts");
    }
}

// ---------------------------------------------------------------------------
// The verdict: what the UI actually needs to decide.
// ---------------------------------------------------------------------------

use crate::known_hosts::{self, HostKey, KeyCheck, KnownHosts};

/// What we know about a host, having asked it for its key and consulted the
/// user's own `known_hosts` — and before sending it anything.
///
/// These map one-to-one onto interface states in the design, which is
/// deliberate: a verdict the UI cannot express is one the user cannot act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trust {
    /// Already in `known_hosts` with this exact key. Connect without asking.
    Trusted,
    /// Never seen. The first-connect prompt: show the fingerprint and let the
    /// user decide.
    Unknown {
        offered: OfferedKey,
        fingerprint: String,
    },
    /// Known, but under other key types only. OpenSSH treats this as new rather
    /// than as an attack, and so do we — servers legitimately add key types, and
    /// firing the full alarm at routine rotation is how alarms get ignored.
    NewKeyType {
        offered: OfferedKey,
        fingerprint: String,
        known: Vec<HostKey>,
    },
    /// Known, and the key is different. This is the alarm.
    Changed {
        offered: OfferedKey,
        fingerprint: String,
        known: Vec<HostKey>,
    },
    /// Explicitly revoked in `known_hosts`. Never offer a way to accept this.
    Revoked {
        offered: OfferedKey,
        fingerprint: String,
    },
}

/// Split the `[host]:port` (or bare `host`) name ssh recorded.
///
/// Taken from what ssh itself wrote rather than resolved separately: a second
/// lookup could disagree with the first, and then Owlery would record a trusted
/// key under a name ssh never looks at.
fn split_host_entry(entry: &str) -> Option<(String, u16)> {
    // Hashed (`|1|…`) or with an address (`host,1.2.3.4`): not a name the
    // verdict can look up. Refused rather than read as "never seen", which is
    // the answer that turns the changed-key alarm into a routine question.
    if entry.contains(['|', ',']) {
        return None;
    }
    Some(split_plain_entry(entry))
}

fn split_plain_entry(entry: &str) -> (String, u16) {
    match entry.strip_prefix('[').and_then(|r| r.rsplit_once("]:")) {
        Some((host, port)) => (host.to_owned(), port.parse().unwrap_or(22)),
        None => (entry.to_owned(), 22),
    }
}

/// Ask the server for its key and weigh it against `known_hosts`.
pub async fn verify(target: &Target) -> Result<Trust, TransportError> {
    let offered = probe(target).await?;
    let Some((host, port)) = split_host_entry(&offered.host_entry) else {
        return Err(TransportError::Connect {
            host: target.host.clone(),
            source: format!(
                "ssh recorded the host as {}, which Owlery cannot check against known_hosts",
                offered.host_entry
            )
            .into(),
        });
    };

    // Every file ssh reads, as one set, the way OpenSSH weighs them. A missing
    // file is the usual case (few machines have a known_hosts2) and counts as
    // empty; no files at all is a first run, not a failure.
    let db = read_all(target)
        .await
        .unwrap_or_else(|| KnownHosts::parse(""));

    let fingerprint = known_hosts::fingerprint(&offered.key_b64).unwrap_or_default();
    Ok(
        match db.check(&host, port, &offered.keytype, &offered.key_b64) {
            KeyCheck::Trusted => Trust::Trusted,
            KeyCheck::Unknown => Trust::Unknown {
                offered,
                fingerprint,
            },
            KeyCheck::NewKeyType { known } => Trust::NewKeyType {
                offered,
                fingerprint,
                known,
            },
            KeyCheck::Mismatch { known } => Trust::Changed {
                offered,
                fingerprint,
                known,
            },
            KeyCheck::Revoked => Trust::Revoked {
                offered,
                fingerprint,
            },
        },
    )
}

/// Record a key the user has accepted, in the user's own `known_hosts`.
///
/// Appends, never rewrites — this is OpenSSH's file and other tools read it.
/// Refuses a revoked key outright: accepting one is not a decision a UI should
/// be able to offer, so it is not one this function can be talked into.
pub async fn trust(target: &Target, offered: &OfferedKey) -> Result<(), TransportError> {
    let Some((host, port)) = split_host_entry(&offered.host_entry) else {
        return Err(TransportError::Connect {
            host: target.host.clone(),
            source: "that host entry cannot be written to known_hosts".into(),
        });
    };
    let path = known_hosts_path(target)
        .await
        .ok_or_else(|| TransportError::Connect {
            host: target.host.clone(),
            source: "could not work out where known_hosts lives".into(),
        })?;

    // Revoked in *any* file ssh reads counts, a system-wide `@revoked` included.
    if let Some(db) = read_all(target).await {
        if db.check(&host, port, &offered.keytype, &offered.key_b64) == KeyCheck::Revoked {
            return Err(TransportError::Connect {
                host: target.host.clone(),
                source: "that key is revoked in known_hosts and must not be trusted".into(),
            });
        }
    }

    known_hosts::append(&path, &host, port, &offered.keytype, &offered.key_b64).map_err(|e| {
        TransportError::Connect {
            host: target.host.clone(),
            source: e.into(),
        }
    })
}

#[cfg(test)]
mod verdict_tests {
    use super::*;

    #[test]
    fn host_entries_split_back_into_host_and_port() {
        assert_eq!(
            split_host_entry("[127.0.0.1]:2222"),
            Some(("127.0.0.1".to_owned(), 2222))
        );
        // A default-port host is stored bare, and must come back as port 22 or
        // the lookup silently misses.
        assert_eq!(
            split_host_entry("example.com"),
            Some(("example.com".to_owned(), 22))
        );
        // IPv6 literals keep their brackets inside the entry form.
        assert_eq!(
            split_host_entry("[::1]:2222"),
            Some(("::1".to_owned(), 2222))
        );
    }

    #[test]
    fn a_hashed_or_addressed_entry_is_refused_not_read_as_unknown() {
        // Read as a name, these found nothing, so every host looked never
        // seen and a changed key got the routine sheet (2026-12-09).
        assert_eq!(split_host_entry("|1|c2FsdA==|aGFzaA=="), None);
        assert_eq!(split_host_entry("example.com,192.0.2.1"), None);
        assert_eq!(split_host_entry("[h]:2222,[192.0.2.1]:2222"), None);
    }
}
