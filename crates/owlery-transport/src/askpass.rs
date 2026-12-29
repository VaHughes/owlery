// SPDX-License-Identifier: GPL-3.0-or-later

//! Pointing `ssh` at a program that can answer it.
//!
//! `ssh` asks for a password or a key passphrase in exactly one way when there
//! is no terminal: it runs `$SSH_ASKPASS` with the prompt as an argument and
//! reads one line from its stdout. `SSH_ASKPASS_REQUIRE=force` is what makes it
//! do so unconditionally rather than only when it happens to have a display.
//!
//! This module sets that up for the current process, so every `ssh` it spawns
//! inherits it. The helper itself lives in `owlery-daemon` — the transport does
//! not care who answers, only that somebody can.
//!
//! Without this, `ssh` in a GUI has no way to ask anything, and every
//! password-authenticated host is simply unreachable.

use std::path::{Path, PathBuf};

/// Environment variable naming the host a prompt is about.
///
/// The prompt text does not reliably say: "Enter passphrase for key
/// '/home/u/.ssh/id_ed25519'" names no host, and a helper that cannot tell which
/// host it is being asked about cannot cache an answer against one.
pub const TAG_VAR: &str = "OWLERY_ASK_TAG";

/// The helper sitting beside the running executable.
///
/// Beside, rather than searched on `PATH`: this must be *our* helper, and a
/// `PATH` lookup is a lookup somebody else can win. Works unchanged for
/// `cargo run` and for an installed layout, because both put the binaries in one
/// directory.
#[must_use]
pub fn helper_beside_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.parent()?.join("owlery-askpass");
    candidate.is_file().then_some(candidate)
}

/// Make `ssh` use `helper` for this process and everything it spawns.
///
/// Returns whether it was installed. A missing helper is not an error: Owlery
/// still works for every key- and agent-authenticated host, which is most of
/// them — it is only the password path that needs this.
pub fn install(helper: &Path) -> bool {
    if !helper.is_file() {
        return false;
    }
    std::env::set_var("SSH_ASKPASS", helper);
    // Without `force`, ssh uses askpass only when it has no terminal *and* a
    // display. A daemon has neither, and would silently fall back to failing.
    std::env::set_var("SSH_ASKPASS_REQUIRE", "force");
    true
}

/// Install the helper beside this executable, if there is one.
pub fn install_default() -> bool {
    helper_beside_exe().is_some_and(|h| install(&h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_helper_is_declined_rather_than_installed() {
        // Pointing ssh at a program that is not there turns every connection
        // into a failure, including the key-authenticated ones that were fine.
        let dir = tempfile::tempdir().unwrap();
        assert!(!install(&dir.path().join("not-here")));
        // ...and a directory is not a program either.
        assert!(!install(dir.path()));
    }
}
