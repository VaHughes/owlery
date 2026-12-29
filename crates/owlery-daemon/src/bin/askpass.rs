// SPDX-License-Identifier: GPL-3.0-or-later

//! `owlery-askpass` — the program `ssh` runs when it needs a password.
//!
//! `ssh` offers exactly one hook for this: run the binary named in
//! `SSH_ASKPASS`, hand it the prompt as an argument, and read one line from its
//! stdout. Everything else about Owlery's credential handling is arranged around
//! that shape.
//!
//! It holds nothing and decides nothing. It asks `io.owlery.Daemon`, prints what
//! it is given, and exits — so there is one place secrets live (the daemon) and
//! one place the user is asked (the window), no matter which process started the
//! `ssh` that needed one.
//!
//! Exiting non-zero with no output is how it says "no": `ssh` then fails the
//! authentication rather than trying an empty password.

use std::io::Write as _;
use std::process::ExitCode;

/// Which host this is about. Set by `owlery-transport` when it spawns `ssh`,
/// because the prompt text alone does not reliably say — "Enter passphrase for
/// key '/home/u/.ssh/id_ed25519'" names no host at all.
const TAG_VAR: &str = "OWLERY_ASK_TAG";

#[zbus::proxy(
    interface = "io.owlery.Secrets1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Secrets {
    fn ask(&self, tag: &str, prompt: &str) -> zbus::Result<String>;
    fn ask_for_job(&self, tag: &str, prompt: &str, job_id: u64) -> zbus::Result<String>;
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let prompt = std::env::args().nth(1).unwrap_or_default();
    let tag = std::env::var(TAG_VAR).unwrap_or_default();

    match ask(&tag, &prompt).await {
        Ok(secret) => {
            // One line, exactly as ssh expects. Written to stdout and nowhere
            // else — never logged, never echoed to stderr.
            let mut out = std::io::stdout();
            if out
                .write_all(format!("{secret}\n").as_bytes())
                .and_then(|()| out.flush())
                .is_err()
            {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            // stderr, so it lands in ssh's own diagnostics and comes back to the
            // user through the connect error rather than vanishing.
            eprintln!("owlery-askpass: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn ask(tag: &str, prompt: &str) -> Result<String, String> {
    let conn = zbus::Connection::session()
        .await
        .map_err(|e| format!("could not reach the session bus: {e}"))?;
    owlery_daemon::caller::register_helper(&conn).await?;
    let proxy = SecretsProxy::new(&conn)
        .await
        .map_err(|e| format!("the Owlery daemon is not running: {e}"))?;
    let answer = if let Ok(id) = std::env::var("OWLERY_JOB_ID") {
        let id = id
            .parse::<u64>()
            .map_err(|_| "invalid queue job context".to_owned())?;
        proxy.ask_for_job(tag, prompt, id).await
    } else {
        proxy.ask(tag, prompt).await
    };
    answer.map_err(|e| format!("no credential was provided: {e}"))
}
