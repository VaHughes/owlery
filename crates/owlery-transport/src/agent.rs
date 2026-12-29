// SPDX-License-Identifier: GPL-3.0-or-later

//! Finding the user's `ssh-agent` when the environment did not bring one.
//!
//! Agent authentication needs nothing from us: we spawn the system `ssh` and it
//! inherits our environment, so `$SSH_AUTH_SOCK` reaches it and the agent is
//! used. That is invariant 13 paying for itself — nothing here implements a
//! key, an agent protocol, or a signature.
//!
//! The problem is one specific way of starting the daemon. A **systemd user
//! service** inherits the systemd user *manager's* environment, not the
//! graphical session's, and `SSH_AUTH_SOCK` is usually not in it — nothing puts
//! it there unless the user has run `systemctl --user import-environment` or
//! written an `environment.d` drop-in. So the same daemon authenticates fine
//! when launched from a terminal and, installed as the unit it ships with,
//! cannot see the agent at all. Measured on a machine where
//! `systemctl --user show-environment` lists `DBUS_SESSION_BUS_ADDRESS` and
//! `WAYLAND_DISPLAY` and no `SSH_AUTH_SOCK`.
//!
//! What the user sees is the worst part: not an error about an agent, but
//! `Permission denied (publickey)`, or a passphrase prompt for a key they had
//! deliberately loaded once. Nothing on screen mentions the agent, because
//! nothing knows it was meant to be there.
//!
//! So when the variable is unset, this looks in the two places a session agent
//! conventionally puts its socket, both inside `$XDG_RUNTIME_DIR` — which is the
//! user's own directory, mode 0700, so adopting a socket found there is not a
//! trust decision. It never overrides a value the environment already carries:
//! a user who set `SSH_AUTH_SOCK` has said which agent they mean, and guessing
//! over the top of that would be this module deciding something it has no
//! business deciding.

use std::path::PathBuf;

/// Where a session agent conventionally listens, relative to `$XDG_RUNTIME_DIR`.
///
/// `ssh-agent.socket` is the path in the `ssh-agent.service` unit that the Arch
/// wiki and most distributions document; `keyring/ssh` is gnome-keyring's, when
/// it is built with its ssh component. Two entries rather than a search: this is
/// a short list of documented conventions, and it should stay one.
const CONVENTIONAL: [&str; 2] = ["ssh-agent.socket", "keyring/ssh"];

/// The agent socket the environment names, if it names one.
#[must_use]
pub fn from_environment() -> Option<PathBuf> {
    let sock = std::env::var_os("SSH_AUTH_SOCK")?;
    // An empty value is not a socket. It is what a shell leaves behind when an
    // agent it started has gone, and ssh treats it as "no agent" — so should we,
    // rather than reporting an agent whose path is the empty string.
    (!sock.is_empty()).then(|| PathBuf::from(sock))
}

/// A socket in one of the conventional places, if one is actually there.
///
/// Checked for being a socket, not merely existing: a stale regular file left at
/// the conventional path would make `ssh` fail differently rather than fall back
/// to the keys on disk, which is a worse outcome than not finding an agent.
#[must_use]
pub fn conventional() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    CONVENTIONAL
        .iter()
        .map(|name| PathBuf::from(&runtime).join(name))
        .find(|p| is_socket(p))
}

#[cfg(unix)]
fn is_socket(path: &std::path::Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

/// What this process will use, and whether it had to go looking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// `$SSH_AUTH_SOCK` was set. Nothing was changed.
    FromEnvironment(PathBuf),
    /// It was not set, and a socket was found in a conventional place.
    Adopted(PathBuf),
    /// No agent. Key files still work; this is not an error.
    None,
}

/// Make an agent reachable by every `ssh` this process spawns.
///
/// Returns what was found, so the caller can *say so* — the whole failure this
/// exists to prevent is invisible, and a daemon that silently found no agent is
/// indistinguishable in its log from one that never needed a key.
pub fn adopt() -> Found {
    if let Some(sock) = from_environment() {
        return Found::FromEnvironment(sock);
    }
    match conventional() {
        Some(sock) => {
            std::env::set_var("SSH_AUTH_SOCK", &sock);
            Found::Adopted(sock)
        }
        None => Found::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// These read and write process-wide environment variables, so they must not
    /// run beside each other. One test, several assertions, rather than a
    /// mutex nobody remembers to take.
    #[test]
    fn an_agent_is_taken_from_the_environment_and_never_guessed_over() {
        let mut env = crate::TestEnv::lock();
        env.save("XDG_RUNTIME_DIR");
        env.save("SSH_AUTH_SOCK");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());

        // Nothing set, nothing there: no agent, and that is not an error.
        std::env::remove_var("SSH_AUTH_SOCK");
        assert_eq!(adopt(), Found::None);
        assert_eq!(from_environment(), None);

        // An empty value is what a shell leaves when the agent it started has
        // gone. ssh reads that as no agent; so must we, rather than handing it
        // a socket path of "".
        std::env::set_var("SSH_AUTH_SOCK", "");
        assert_eq!(from_environment(), None);

        // A value the user set is theirs. It is used even though it does not
        // exist, and the conventional paths are not consulted at all — they
        // would be second-guessing a choice already made.
        let listener = std::os::unix::net::UnixListener::bind(dir.path().join("ssh-agent.socket"))
            .expect("bind a socket at the conventional path");
        std::env::set_var("SSH_AUTH_SOCK", "/nowhere/at/all");
        assert_eq!(
            adopt(),
            Found::FromEnvironment(PathBuf::from("/nowhere/at/all"))
        );

        // Unset, with a real socket at the conventional path: adopted, and the
        // variable is now set so every spawned ssh inherits it.
        std::env::remove_var("SSH_AUTH_SOCK");
        assert_eq!(adopt(), Found::Adopted(dir.path().join("ssh-agent.socket")));
        assert_eq!(
            from_environment(),
            Some(dir.path().join("ssh-agent.socket"))
        );
        drop(listener);

        // A plain file at the conventional path is not an agent. Pointing ssh
        // at one makes it fail differently rather than fall back to key files.
        std::env::remove_var("SSH_AUTH_SOCK");
        std::fs::remove_file(dir.path().join("ssh-agent.socket")).unwrap();
        std::fs::write(dir.path().join("ssh-agent.socket"), b"not a socket").unwrap();
        assert_eq!(adopt(), Found::None);
    }
}
