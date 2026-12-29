// SPDX-License-Identifier: GPL-3.0-or-later
//! The CLI asks the daemon to plan, queue, snapshot, and journal all work.
use anyhow::{bail, Context};
use owlery_daemon::{
    commands::{Command, Preview, ResultView},
    queue::Direction,
    service::JobView,
};
use std::{
    io::{IsTerminal, Write},
    time::Duration,
};

const HELP: &str = "Owlery CLI — uses the same saved profiles and daemon as the window

  owlery-cli --version
  owlery-cli profiles
  owlery-cli ls PROFILE [REMOTE_PATH]
  owlery-cli cp PROFILE LOCAL REMOTE [--download] [--replace] [--yes] [--detach]
  owlery-cli mv PROFILE LOCAL REMOTE [--download] [--replace] [--yes] [--detach]
  owlery-cli rm PROFILE REMOTE [--yes] [--detach]
  owlery-cli sync PROFILE --dry-run [--download] [--mirror] [--exclude PATTERN]
  owlery-cli remote-copy SOURCE_PROFILE DEST_PROFILE PATH... [--replace] [--yes]

Remote paths are relative to the saved remote folder. Local paths must lie
within the profile's local folder. Relative paths start there. cp and mv copy
one regular file. sync --dry-run reviews complete trees without changing them.
The default transfer direction is upload. Replacements require --replace
and confirmation. --yes is explicit noninteractive confirmation.
The GUI may be needed to answer host-key or credential questions.
Ctrl+C requests cancellation. A final request already sent can still finish.
";

struct Args {
    command: Command,
    yes: bool,
    replace: bool,
    detach: bool,
}
fn parse(raw: &[String]) -> anyhow::Result<Args> {
    let Some(op) = raw.first() else {
        bail!("{HELP}")
    };
    let mut positional = Vec::new();
    let (mut yes, mut replace, mut detach, mut download, mut dry, mut mirror) =
        (false, false, false, false, false, false);
    let mut excludes = Vec::new();
    let mut args = raw[1..].iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--yes" => yes = true,
            "--replace" => replace = true,
            "--detach" => detach = true,
            "--download" => download = true,
            "--dry-run" => dry = true,
            "--mirror" => mirror = true,
            "--exclude" => excludes.push(args.next().context("--exclude needs a pattern")?.clone()),
            "--" => {
                positional.extend(args.cloned());
                break;
            }
            flag if flag.starts_with('-') => bail!("unknown option {flag}"),
            _ => positional.push(arg.clone()),
        }
    }
    if op != "sync" && (dry || mirror || !excludes.is_empty()) {
        bail!("--dry-run, --mirror and --exclude are only supported by sync; nothing queued");
    }
    if !matches!(op.as_str(), "cp" | "mv" | "sync") && download {
        bail!("--download is only supported by cp, mv and sync");
    }
    if !matches!(op.as_str(), "cp" | "mv") && replace {
        bail!("--replace is only supported by cp and mv");
    }
    let profile = positional
        .first()
        .context("a saved profile name is required")?
        .clone();
    let direction = if download {
        Direction::Download
    } else {
        Direction::Upload
    };
    let command = match op.as_str() {
        "ls" if positional.len() <= 2 => Command::List {
            profile,
            path: positional.get(1).cloned().unwrap_or_default(),
        },
        "cp" | "mv" if positional.len() == 3 => {
            let local = positional[1].clone();
            let remote = positional[2].clone();
            if op == "cp" {
                Command::Copy {
                    profile,
                    local,
                    remote,
                    direction,
                }
            } else {
                Command::Move {
                    profile,
                    local,
                    remote,
                    direction,
                }
            }
        }
        "rm" if positional.len() == 2 => Command::Delete {
            profile,
            path: positional[1].clone(),
        },
        "sync" if positional.len() == 1 && dry => Command::Sync {
            profile,
            direction,
            excludes,
            mirror,
        },
        "sync" => bail!(
            "sync requires --dry-run; use Automations or the GUI sync plan to run a tree sync"
        ),
        _ => bail!("invalid command or arguments\n{HELP}"),
    };
    Ok(Args {
        command,
        yes,
        replace,
        detach,
    })
}
fn confirm(yes: bool) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        bail!(
            "confirmation requires a terminal; pass --yes to explicitly approve noninteractively"
        );
    }
    eprint!("Type yes to execute this command: ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    if line.trim() != "yes" {
        bail!("cancelled; nothing queued");
    }
    Ok(())
}
/// Text for a terminal, with control characters (newline and tab aside) and
/// text-direction overrides written as escapes.
///
/// Errors and previews quote file names, and file names come from servers. A
/// name holding `ESC ]` could otherwise send the terminal commands, retitle
/// it, or rewrite what is already on screen.
fn terminal_safe(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let bidi = matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        if (c.is_control() && c != '\n' && c != '\t') || bidi {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("owlery-cli: {}", terminal_safe(&format!("{e:#}")));
        std::process::exit(1);
    }
}
async fn run() -> anyhow::Result<()> {
    // `args_os`: `args` panics on an argument that is not UTF-8, which a file
    // name from an old archive can be. Refused in a sentence instead; every
    // path crosses the bus as a string, so there is nothing else to do.
    let raw = std::env::args_os()
        .skip(1)
        .map(|a| {
            a.into_string().map_err(|a| {
                anyhow::anyhow!(
                    "{} is not valid UTF-8, and Owlery can only pass UTF-8 names to the daemon",
                    a.to_string_lossy()
                )
            })
        })
        .collect::<anyhow::Result<Vec<String>>>()?;
    if matches!(raw.first().map(String::as_str), Some("--version" | "-V")) {
        println!("owlery-cli {}", owlery_daemon::RELEASE);
        return Ok(());
    }
    // Not after `--`, where `--help` is a file's name.
    if raw.is_empty()
        || raw
            .iter()
            .take_while(|a| *a != "--")
            .any(|a| a == "--help" || a == "-h")
    {
        print!("{HELP}");
        return Ok(());
    }
    let connection = zbus::Connection::session()
        .await
        .context("connect to the session bus")?;
    // `flatpak run --command=owlery-cli`: nothing activates the daemon there.
    if let Err(e) = owlery_daemon::sandbox::ensure_running(&connection).await {
        eprintln!("owlery-cli: {e}");
    }
    let proxy = zbus::Proxy::new(
        &connection,
        "io.owlery.Daemon",
        "/io/owlery/Daemon",
        "io.owlery.Commands1",
    )
    .await?;
    if raw[0] == "profiles" {
        let json: String = proxy.call("Profiles", &()).await?;
        // `terminal_safe` as well as JSON: serde_json leaves C1 controls and
        // bidi overrides in a string as they are, and a profile's names are
        // not ours to trust with the terminal.
        println!(
            "{}",
            terminal_safe(&serde_json::to_string_pretty(&serde_json::from_str::<
                serde_json::Value,
            >(&json)?)?)
        );
        return Ok(());
    }
    if raw[0] == "remote-copy" {
        return remote_copy(&connection, &proxy, &raw[1..]).await;
    }
    let args = parse(&raw)?;
    let json: String = proxy
        .call("Prepare", &(serde_json::to_string(&args.command)?,))
        .await
        .context("prepare command")?;
    let preview: Preview = serde_json::from_str(&json)?;
    println!("{}", terminal_safe(&preview.description));
    for row in &preview.rows {
        println!("{}", terminal_safe(&row.to_string()));
    }
    if preview.replaces && !args.replace {
        bail!("destination exists; review it and pass --replace to permit replacement");
    }
    if args.command.mutates() {
        confirm(args.yes)?;
    }
    let json: String = proxy.call("Execute", &(preview.id, args.replace)).await?;
    let result: ResultView = serde_json::from_str(&json)?;
    if !result.jobs.is_empty() {
        println!("Queued jobs: {:?}", result.jobs);
        if !args.detach {
            wait(&connection, &result.jobs).await?;
            println!("Completed.");
        }
    }
    Ok(())
}
async fn wait(connection: &zbus::Connection, ids: &[u64]) -> anyhow::Result<()> {
    let proxy = zbus::Proxy::new(
        connection,
        "io.owlery.Daemon",
        "/io/owlery/Daemon",
        "io.owlery.Queue1",
    )
    .await?;
    // One Ctrl-C listener for the whole wait, made before the first `List`:
    // a new one each pass missed a Ctrl-C pressed while `List` was running,
    // and the user had to press it again (2026-12-09).
    let interrupted = tokio::signal::ctrl_c();
    tokio::pin!(interrupted);
    loop {
        let jobs: Vec<JobView> = tokio::select! {
            jobs = proxy.call("List", &()) => jobs?,
            signal = &mut interrupted => {
                signal?;
                return cancel(&proxy, ids).await;
            }
        };
        let mut done = 0;
        for id in ids {
            let job = jobs.iter().find(|j| j.id == *id).with_context(|| {
                format!("job {id} disappeared before completion could be confirmed")
            })?;
            if job.state == "done" {
                done += 1;
            } else if job.state == "failed" && !job.will_retry {
                bail!("job {id} failed: {}", job.detail);
            }
        }
        if done == ids.len() {
            return Ok(());
        }
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(300)) => {}
            signal = &mut interrupted => {
                signal?;
                return cancel(&proxy, ids).await;
            }
        }
    }
}

/// Interrupt waiting even if one job is already too late to cancel. Try
/// every job in the batch and report only cancellations we can confirm.
async fn cancel(proxy: &zbus::Proxy<'_>, ids: &[u64]) -> anyhow::Result<()> {
    let mut unresolved = Vec::new();
    for id in ids {
        let result: zbus::Result<()> = proxy.call("CancelPending", &(*id,)).await;
        if let Err(error) = result {
            let reason = error.to_string();
            let reason = reason
                .strip_prefix("org.freedesktop.DBus.Error.Failed: ")
                .unwrap_or(&reason);
            unresolved.push(format!("Job {id} · {reason}"));
        }
    }
    if !unresolved.is_empty() {
        bail!(
            "Stopped waiting. The following work may still finish. Check Transfers and History.\n{}",
            unresolved.join("\n")
        );
    }
    bail!("cancelled queued work")
}
fn parse_remote_copy(raw: &[String]) -> anyhow::Result<(Vec<String>, bool, bool)> {
    let (mut yes, mut replace) = (false, false);
    let mut values = Vec::new();
    let mut args = raw.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--yes" => yes = true,
            "--replace" => replace = true,
            "--" => {
                values.extend(args.cloned());
                break;
            }
            flag if flag.starts_with('-') => bail!("unknown remote-copy option {flag}"),
            _ => values.push(arg.clone()),
        }
    }
    if values.len() < 3 {
        bail!("remote-copy needs source profile, destination profile, and relative paths");
    }
    Ok((values, yes, replace))
}
async fn remote_copy(
    connection: &zbus::Connection,
    profiles: &zbus::Proxy<'_>,
    raw: &[String],
) -> anyhow::Result<()> {
    let (values, yes, replace) = parse_remote_copy(raw)?;
    let json: String = profiles.call("Profiles", &()).await?;
    let saved: Vec<owlery_daemon::profiles::Bookmark> = serde_json::from_str(&json)?;
    let get = |name: &str| -> anyhow::Result<&owlery_daemon::profiles::Bookmark> {
        let found: Vec<_> = saved.iter().filter(|p| p.name == name).collect();
        if found.len() != 1 {
            bail!("expected one saved profile named {name:?}");
        }
        Ok(found[0])
    };
    let source = get(&values[0])?;
    let destination = get(&values[1])?;
    owlery_daemon::commands::validate_host(&source.host).map_err(anyhow::Error::msg)?;
    owlery_daemon::commands::validate_host(&destination.host).map_err(anyhow::Error::msg)?;
    let request = serde_json::json!({"source_host":source.host,"source_root":source.remote,"destination_host":destination.host,"destination_root":destination.remote,"paths":values[2..],"replace":replace});
    let proxy = zbus::Proxy::new(
        connection,
        "io.owlery.Daemon",
        "/io/owlery/Daemon",
        "io.owlery.RemoteCopy1",
    )
    .await?;
    let json: String = proxy.call("Prepare", &(request.to_string(),)).await?;
    let plan: serde_json::Value = serde_json::from_str(&json)?;
    println!("{}", terminal_safe(&serde_json::to_string_pretty(&plan)?));
    confirm(yes)?;
    let id = plan["id"].as_str().context("plan has no id")?;
    let _: () = proxy.call("Execute", &(id,)).await?;
    println!("Started remote-copy plan {id}. Inspect its status in Owlery.");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cannot_send_the_terminal_commands() {
        assert_eq!(
            terminal_safe("cannot walk a\u{1b}]0;pwned\u{7}b"),
            "cannot walk a\\u{1b}]0;pwned\\u{7}b"
        );
        assert_eq!(terminal_safe("two\nlines\tok"), "two\nlines\tok");
        assert_eq!(terminal_safe("x\u{202e}y"), "x\\u{202e}y");
    }

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| (*s).into()).collect()
    }
    #[test]
    fn sync_never_executes_by_accident() {
        assert!(parse(&args(&["sync", "p"])).is_err());
        assert!(matches!(
            parse(&args(&["sync", "p", "--dry-run", "--mirror"]))
                .unwrap()
                .command,
            Command::Sync { mirror: true, .. }
        ));
    }
    #[test]
    fn replacements_are_explicit() {
        let parsed = parse(&args(&["cp", "profile name", "local", "remote", "--yes"])).unwrap();
        assert!(!parsed.replace);
        assert!(parsed.yes);
    }
    #[test]
    fn unknown_flags_and_wrong_arity_fail() {
        assert!(parse(&args(&["rm", "p", "file", "other"])).is_err());
        assert!(parse(&args(&["cp", "p", "l", "r", "--force"])).is_err());
    }
    #[test]
    fn a_dry_run_flag_never_turns_into_a_mutating_command() {
        for command in [
            vec!["cp", "p", "l", "r", "--dry-run", "--yes"],
            vec!["mv", "p", "l", "r", "--dry-run", "--yes"],
            vec!["rm", "p", "r", "--dry-run", "--yes"],
            vec!["cp", "p", "l", "r", "--exclude", "private"],
        ] {
            assert!(parse(&args(&command)).is_err());
        }
        assert!(
            parse_remote_copy(&args(&["source", "target", "file", "--dry-run", "--yes"])).is_err()
        );
        let (values, yes, replace) =
            parse_remote_copy(&args(&["source", "target", "--", "--yes", "--replace"])).unwrap();
        assert_eq!(&values[2..], ["--yes", "--replace"]);
        assert!(!yes && !replace);
    }
}
