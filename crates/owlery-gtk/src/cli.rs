// SPDX-License-Identifier: GPL-3.0-or-later

//! What the command line asked for.
//!
//! Parsed by us, before GTK sees anything: `GApplication` would read a host
//! alias as an unknown option and refuse to start. Two things arrive this way,
//! and they are kept apart by an explicit flag rather than by guessing:
//!
//! ```text
//! owlery                                  the connect sheet
//! owlery <host-alias> [remote-path]       straight to that host
//! owlery --send <file>...                 files to send, from a drop on the icon
//! ```
//!
//! `--send` is explicit because the alternative — "an argument that names an
//! existing file is a file, otherwise it is a host" — is a rule that changes
//! meaning with the working directory. A `.desktop` launch runs from `/`, a
//! terminal from wherever the user is, and a host called `notes` next to a
//! folder called `notes` would connect from one and upload from the other.
//! The `.desktop` file writes `--send %F`, so a drop on the icon can never be
//! read as a host, whatever the files are called. A normal launcher click
//! removes `%F`, leaving just `--send`, which opens the connect sheet.
//!
//! Pure: every shape of argument list is a unit test, and the binary only
//! renders the answer.

use std::path::PathBuf;

/// What to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Open the window: the sheet, or `host` directly, at `remote` if given.
    /// `send` is whatever `--send` named, possibly nothing.
    Open {
        host: Option<String>,
        remote: Option<String>,
        send: Vec<PathBuf>,
    },
    Help,
    Version,
    /// Refused, with the sentence to print.
    Usage(String),
}

/// The flag that says the rest of the line is files.
pub const SEND: &str = "--send";

/// Read the arguments after the program name.
#[must_use]
pub fn parse<I, S>(args: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut host = None;
    let mut remote = None;
    let mut send = Vec::new();
    let mut positional = 0usize;
    let mut sending = false;
    let mut options_done = false;
    for arg in args {
        let arg = arg.as_ref();
        if sending {
            send.push(PathBuf::from(arg));
            continue;
        }
        match arg {
            "-h" | "--help" if !options_done => return Command::Help,
            "-V" | "--version" if !options_done && positional == 0 => return Command::Version,
            SEND if !options_done => sending = true,
            // Everything after `--` is positional, the way every other
            // program reads it; here that can only be the host and path.
            // It used to be skipped and nothing more, so `owlery -- -h`
            // still printed help and `owlery -- -dir` was "unknown option".
            "--" if !options_done => options_done = true,
            other if other.starts_with('-') && positional == 0 && !options_done => {
                return Command::Usage(format!(
                    "owlery: unknown option `{other}` — try `owlery --help`"
                ));
            }
            other => {
                positional += 1;
                match positional {
                    1 => host = Some(other.to_owned()),
                    2 => remote = Some(other.to_owned()),
                    _ => {
                        return Command::Usage(format!(
                            "owlery: unexpected argument `{other}` — one host and one path at most"
                        ))
                    }
                }
            }
        }
    }
    Command::Open { host, remote, send }
}

/// The help text, one string so the test and the binary print the same thing.
#[must_use]
pub fn help() -> String {
    [
        "usage: owlery [host-alias] [remote-path]",
        "       owlery --send <file>...",
        "       owlery --version",
        "",
        "  With no arguments Owlery opens the connect sheet, which lists the",
        "  Host entries in your ssh config.",
        "  [host-alias] is one of those entries, exactly as you would type it",
        "  after `ssh`; naming one skips the sheet. Set OWLERY_SSH_CONFIG to",
        "  read a config file other than ~/.ssh/config.",
        "  [remote-path] opens there instead of wherever the server starts you.",
        "  --send <file>... hands Owlery files to upload — what dropping them on",
        "  its icon does. They wait in the window until you connect somewhere",
        "  and say where they go. With no files it opens the window normally.",
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    #[test]
    fn after_a_double_dash_nothing_is_an_option() {
        assert_eq!(
            parse(["--", "-h"]),
            Command::Open {
                host: Some("-h".to_owned()),
                remote: None,
                send: Vec::new(),
            }
        );
        assert!(
            matches!(parse(["--", "host", "-dir"]), Command::Open { remote: Some(r), .. } if r == "-dir")
        );
        assert_eq!(
            parse(["-h", "--"]),
            Command::Help,
            "before it, still an option"
        );
    }

    use super::*;

    fn open(host: Option<&str>, remote: Option<&str>, send: &[&str]) -> Command {
        Command::Open {
            host: host.map(str::to_owned),
            remote: remote.map(str::to_owned),
            send: send.iter().map(PathBuf::from).collect(),
        }
    }

    #[test]
    fn nothing_is_the_sheet_and_a_host_skips_it() {
        assert_eq!(parse(Vec::<&str>::new()), open(None, None, &[]));
        assert_eq!(parse(["prod"]), open(Some("prod"), None, &[]));
        assert_eq!(
            parse(["prod", "/srv/www"]),
            open(Some("prod"), Some("/srv/www"), &[])
        );
    }

    #[test]
    fn a_third_positional_is_refused_as_it_always_was() {
        let Command::Usage(msg) = parse(["prod", "/srv", "extra"]) else {
            panic!("three positionals are too many");
        };
        assert!(msg.contains("`extra`"), "{msg}");
    }

    #[test]
    fn send_takes_everything_after_it_as_files_whatever_they_look_like() {
        // A dropped file can be called anything, including `--help` or the
        // name of a host. Once `--send` has been seen nothing is an option.
        assert_eq!(
            parse(["--send", "/home/u/notes.txt", "--help", "prod"]),
            open(None, None, &["/home/u/notes.txt", "--help", "prod"])
        );
    }

    #[test]
    fn send_can_follow_a_host_so_a_launcher_can_do_both() {
        assert_eq!(
            parse(["prod", "--send", "a.txt"]),
            open(Some("prod"), None, &["a.txt"])
        );
    }

    #[test]
    fn desktop_launch_without_files_opens_the_sheet() {
        // Desktop launchers remove %F when no files were supplied.
        let desktop = include_str!("../data/io.owlery.Owlery.desktop");
        let exec = desktop
            .lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .unwrap();
        let args: Vec<_> = exec
            .split_whitespace()
            .skip(1)
            .filter(|arg| *arg != "%F")
            .collect();
        assert_eq!(parse(args), open(None, None, &[]));
        assert_eq!(parse(["prod", "--send"]), open(Some("prod"), None, &[]));
    }

    #[test]
    fn version_is_only_an_option_before_a_host_or_file() {
        assert_eq!(parse(["--version"]), Command::Version);
        assert_eq!(parse(["-V"]), Command::Version);
        assert_eq!(
            parse(["--send", "--version"]),
            open(None, None, &["--version"])
        );
        assert_eq!(
            parse(["--", "--version"]),
            open(Some("--version"), None, &[])
        );
        assert_eq!(parse(["prod", "-V"]), open(Some("prod"), Some("-V"), &[]));
    }

    #[test]
    fn help_is_help_and_an_unknown_option_says_so() {
        assert_eq!(parse(["--help"]), Command::Help);
        assert_eq!(parse(["-h"]), Command::Help);
        let Command::Usage(msg) = parse(["--verbose"]) else {
            panic!("unknown options are refused");
        };
        assert!(msg.contains("`--verbose`"), "{msg}");
        assert!(help().contains("--send"), "the help names the flag");
    }
}
