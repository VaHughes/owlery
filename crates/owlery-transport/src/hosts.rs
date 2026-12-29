// SPDX-License-Identifier: GPL-3.0-or-later

//! Listing the hosts a user has already configured — and nothing more.
//!
//! This is the one place Owlery reads `ssh_config` itself, and the boundary is
//! narrow on purpose. The rule is that we never parse ssh_config, and
//! that stands for everything that *decides* anything: HostName, Port, User,
//! IdentityFile, ProxyJump and the rest are resolved by `ssh(1)`, which is why
//! they work in corners we have never tested. But no `ssh` subcommand will list
//! the aliases in a config, and a connect sheet with an empty list is a connect
//! sheet nobody uses.
//!
//! So the split is: **we enumerate names, ssh resolves them.** [`aliases`] scans
//! for `Host` lines and returns the connectable names in the order the file
//! lists them. [`resolve`] then asks `ssh -G` what one of those names means. If
//! the two ever disagree about what a host *is*, ssh is right, because ssh is
//! the only one being asked.
//!
//! Not supported, and deliberately: `Match` blocks contribute no aliases (they
//! are conditions, not names), an `Include` glob that spans more than one path
//! component is skipped rather than half-implemented, and an `Include` that sits
//! inside a `Host` block is followed only when that block would match anything.
//! Each is noted where it happens.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::known_hosts::wildcard_match;
use crate::{Target, TransportError};

/// `~/.ssh/config`, if this machine has a home directory.
///
/// One nuance worth knowing before it bites: this resolves `~` from `$HOME`,
/// while `ssh` resolves its own default from the passwd database. They agree for
/// every real user and disagree only when `$HOME` has been overridden — which is
/// exactly what a test harness does, so a harness that points `$HOME` at a
/// scratch directory will see Owlery *list* hosts from the scratch config while
/// `ssh -G` resolves them from the real one.
#[must_use]
pub fn default_config_path() -> Option<PathBuf> {
    directories::UserDirs::new().map(|d| d.home_dir().join(".ssh").join("config"))
}

/// Every connectable `Host` alias in `config`, in file order, deduplicated.
///
/// "Connectable" excludes what OpenSSH itself would never let you type after
/// `ssh`: patterns with `*` or `?` (they configure a *set* of hosts — `Host *`
/// is the near-universal defaults block, and listing it as somewhere to connect
/// would be nonsense) and negations, which subtract from a set rather than
/// naming a host.
///
/// A missing or unreadable file is an empty list, not an error: plenty of people
/// have no `~/.ssh/config` at all, and that is a connect sheet with a typing
/// field rather than a failure to report.
#[must_use]
pub fn aliases(config: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut visited = HashSet::new();
    scan(config, &mut found, &mut seen, &mut visited, 0);
    found
}

/// OpenSSH's own limit on nested includes. Matched rather than invented so a
/// config that works in `ssh` works here.
const MAX_INCLUDE_DEPTH: usize = 16;

/// Whether an `Include` at this point in the file applies to every host.
///
/// `Include` is a directive like any other: inside `Host prod` it is processed
/// only when you are connecting to `prod`. Following one unconditionally lists
/// hosts that `ssh` would never resolve from that file — they appear in the
/// sheet, and then fail to connect for a reason nothing on screen explains.
/// (Found exactly that way: an `Include` accidentally left inside the last
/// `Host` block listed its hosts, and `ssh -G` resolved each of them to its own
/// name.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Before any block, so it applies to everything.
    TopLevel,
    /// Inside `Host *` or similar — still applies to everything.
    Universal,
    /// Inside a block that matches only some hosts, or a `Match` whose condition
    /// we do not evaluate.
    Conditional,
}

impl Scope {
    const fn follows_include(self) -> bool {
        matches!(self, Scope::TopLevel | Scope::Universal)
    }
}

fn scan(
    path: &Path,
    found: &mut Vec<String>,
    seen: &mut HashSet<String>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) {
    if depth > MAX_INCLUDE_DEPTH {
        return;
    }
    // A config that includes itself is a config that would hang us. Cheap to
    // guard, and impossible to debug from a frozen window.
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(key) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };

    let mut scope = Scope::TopLevel;
    for line in text.lines() {
        let Some((keyword, rest)) = split_directive(line) else {
            continue;
        };
        // Keywords are case-insensitive in ssh_config, and people do write
        // `HOST` and `host`.
        match keyword.to_ascii_lowercase().as_str() {
            "host" => {
                let patterns = tokens(rest);
                scope = if patterns.iter().any(|p| p == "*") {
                    Scope::Universal
                } else {
                    Scope::Conditional
                };
                for pattern in patterns {
                    if is_connectable(&pattern) && seen.insert(pattern.clone()) {
                        found.push(pattern);
                    }
                }
            }
            // A `Match` condition can be anything, including `exec`, so it is
            // never treated as applying to everything.
            "match" => scope = Scope::Conditional,
            "include" if scope.follows_include() => {
                for pattern in tokens(rest) {
                    for file in expand_include(&pattern, path) {
                        scan(&file, found, seen, visited, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Split `keyword value...`, tolerating the `keyword=value` form and leading
/// whitespace, and skipping comments and blank lines — all of which ssh accepts
/// and real configs contain.
fn split_directive(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let split_at = line.find([' ', '\t', '='])?;
    let (keyword, rest) = line.split_at(split_at);
    Some((keyword, rest.trim_start_matches([' ', '\t', '='])))
}

/// Split a value into tokens, honouring the double quotes ssh allows around
/// names with spaces in them.
fn tokens(rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in rest.chars() {
        match c {
            '"' => quoted = !quoted,
            // A comment can follow a value on the same line.
            '#' if !quoted => break,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// A pattern you could actually type after `ssh`.
fn is_connectable(pattern: &str) -> bool {
    !pattern.is_empty()
        && !pattern.starts_with('!')
        && !pattern.contains('*')
        && !pattern.contains('?')
}

/// Files an `Include` refers to.
///
/// Relative paths resolve against the including file's directory, which is what
/// ssh does for a user config (`~/.ssh`), and `~` expands to the home directory.
/// Globbing is applied to the final component only: `conf.d/*.conf` works,
/// `*/*.conf` is skipped rather than guessed at, because a half-right expansion
/// would silently list the wrong hosts.
fn expand_include(pattern: &str, including: &Path) -> Vec<PathBuf> {
    let expanded = match pattern.strip_prefix("~/") {
        Some(rest) => match directories::UserDirs::new() {
            Some(dirs) => dirs.home_dir().join(rest),
            None => return Vec::new(),
        },
        None => {
            let p = Path::new(pattern);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                including.parent().unwrap_or(Path::new(".")).join(p)
            }
        }
    };

    let Some(name) = expanded.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    if !name.contains('*') && !name.contains('?') {
        return vec![expanded];
    }
    let parent = expanded.parent().unwrap_or(Path::new("."));
    // A glob anywhere but the last component: skipped. See the doc comment.
    if parent.to_string_lossy().contains(['*', '?']) {
        return Vec::new();
    }

    let Ok(read) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut matched: Vec<PathBuf> = read
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| wildcard_match(name, n))
        })
        .map(|e| e.path())
        .collect();
    // `read_dir` yields in whatever order the filesystem feels like, and a
    // connect sheet whose list reshuffles between launches is a connect sheet
    // that has to be re-read every time. ssh sorts these too.
    matched.sort();
    matched
}

// ---------------------------------------------------------------------------
// What a name means — answered by ssh, not by us
// ---------------------------------------------------------------------------

/// What `ssh` says an alias resolves to.
///
/// Every field is ssh's answer, including the defaults it fills in, so a sheet
/// showing this is showing what would actually be connected to — not what our
/// reading of the config suggests.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Resolved {
    pub host_name: String,
    pub user: String,
    pub port: u16,
    /// `None` when ssh reports the literal `none`, which is its way of saying
    /// "no jump host" and is not a hostname.
    pub proxy_jump: Option<String>,
    pub identity_files: Vec<String>,
}

/// Ask `ssh -G` what `target` means. No connection is made.
///
/// `-G` runs the full configuration resolution — every `Host` and `Match` block,
/// every `Include`, every default — and prints the result. It is the answer to
/// "what would `ssh` do", which is the only question worth asking, and it costs
/// no network.
pub async fn resolve(target: &Target) -> Result<Resolved, TransportError> {
    let mut cmd = tokio::process::Command::new("ssh");
    crate::ssh_config::apply(&mut cmd, target.config_file.as_deref());
    crate::system_ssh::check_host(&target.host)?;
    cmd.arg("-G")
        .arg("--")
        .arg(&target.host)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);

    // `-G` makes no connection, but a config's `Match exec` runs a command,
    // and nothing else bounds that.
    let out = tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output())
        .await
        .map_err(|_| TransportError::Connect {
            host: target.host.clone(),
            source: "ssh did not finish reading its configuration within 30s".into(),
        })?
        .map_err(|e| TransportError::Connect {
            host: target.host.clone(),
            source: e.into(),
        })?;
    if !out.status.success() {
        return Err(TransportError::Connect {
            host: target.host.clone(),
            source: format!(
                "ssh could not resolve the host: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )
            .into(),
        });
    }
    Ok(parse_resolved(&String::from_utf8_lossy(&out.stdout)))
}

/// Parse `ssh -G` output: one lowercase `keyword value` per line.
fn parse_resolved(text: &str) -> Resolved {
    let mut r = Resolved::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let value = value.trim();
        match key {
            "hostname" => r.host_name = value.to_owned(),
            "user" => r.user = value.to_owned(),
            "port" => r.port = value.parse().unwrap_or(22),
            // ssh prints the string "none" rather than omitting the key.
            "proxyjump" if value != "none" => r.proxy_jump = Some(value.to_owned()),
            "identityfile" => r.identity_files.push(value.to_owned()),
            _ => {}
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn config(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, body).unwrap();
        path
    }

    // ---- what counts as a host ---------------------------------------------

    #[test]
    fn aliases_come_back_in_file_order() {
        // Order is the user's own grouping, and re-sorting it alphabetically
        // would scatter a carefully arranged config across the sheet.
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(
            dir.path(),
            "config",
            "Host prod\n  HostName prod.example\n\nHost staging\n\nHost db-01\n",
        );
        assert_eq!(aliases(&cfg), ["prod", "staging", "db-01"]);
    }

    #[test]
    fn one_line_can_name_several_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), "config", "Host web1 web2 web3\n  User deploy\n");
        assert_eq!(aliases(&cfg), ["web1", "web2", "web3"]);
    }

    #[test]
    fn patterns_that_are_not_hosts_are_left_out() {
        // `Host *` is the near-universal defaults block. Offering it as
        // somewhere to connect would be nonsense, and `!` subtracts from a set
        // rather than naming anything.
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(
            dir.path(),
            "config",
            "Host *\n  ServerAliveInterval 60\n\nHost *.example.com\n\nHost web?\n\n\
             Host !bad good\n\nHost real\n",
        );
        assert_eq!(aliases(&cfg), ["good", "real"]);
    }

    #[test]
    fn the_awkward_spellings_ssh_accepts_are_accepted_here() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(
            dir.path(),
            "config",
            "# a comment\n\n   host indented\n\
             HOST shouty\n\
             Host=equals\n\
             Host  spaced   out\n\
             Host trailing # with a comment\n",
        );
        assert_eq!(
            aliases(&cfg),
            ["indented", "shouty", "equals", "spaced", "out", "trailing"]
        );
    }

    #[test]
    fn a_host_named_twice_is_listed_once() {
        // Perfectly legal in ssh_config — a second block adds settings — but a
        // sheet that lists it twice looks broken.
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(
            dir.path(),
            "config",
            "Host prod\n  User a\n\nHost prod\n  Port 2222\n",
        );
        assert_eq!(aliases(&cfg), ["prod"]);
    }

    #[test]
    fn match_blocks_contribute_nothing() {
        // They are conditions, not names. Listing the word after `Match` as a
        // host is a bug someone will otherwise write.
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(
            dir.path(),
            "config",
            "Match host prod exec \"true\"\n  User deploy\n\nHost actual\n",
        );
        assert_eq!(aliases(&cfg), ["actual"]);
    }

    #[test]
    fn no_config_at_all_is_an_empty_list_not_a_failure() {
        // The common case for a new user, and it should open a connect sheet
        // with a typing field rather than reporting an error.
        let dir = tempfile::tempdir().unwrap();
        assert!(aliases(&dir.path().join("nothing-here")).is_empty());
    }

    // ---- Include -------------------------------------------------------------

    #[test]
    fn include_pulls_in_more_hosts_relative_to_the_including_file() {
        let dir = tempfile::tempdir().unwrap();
        config(dir.path(), "conf.d/work", "Host work-a\nHost work-b\n");
        let cfg = config(
            dir.path(),
            "config",
            "Include conf.d/work\n\nHost personal\n",
        );
        assert_eq!(aliases(&cfg), ["work-a", "work-b", "personal"]);
    }

    #[test]
    fn include_globs_and_the_result_is_ordered() {
        // `read_dir` returns whatever order the filesystem likes; a sheet whose
        // list reshuffles between launches cannot be learned.
        let dir = tempfile::tempdir().unwrap();
        config(dir.path(), "conf.d/20-b.conf", "Host beta\n");
        config(dir.path(), "conf.d/10-a.conf", "Host alpha\n");
        config(dir.path(), "conf.d/notes.txt", "Host ignored\n");
        let cfg = config(dir.path(), "config", "Include conf.d/*.conf\n");
        assert_eq!(aliases(&cfg), ["alpha", "beta"]);
    }

    #[test]
    fn an_include_inside_a_host_block_is_not_followed() {
        // ssh processes it only when connecting to that host, so listing its
        // hosts would put entries in the sheet that ssh cannot resolve. Found
        // in a real config where the Include had drifted into the last block.
        let dir = tempfile::tempdir().unwrap();
        config(dir.path(), "extra", "Host hidden\n");
        let cfg = config(
            dir.path(),
            "config",
            "Host only-me\n  HostName x\n  Include extra\n",
        );
        assert_eq!(aliases(&cfg), ["only-me"]);
    }

    #[test]
    fn an_include_that_applies_to_every_host_is_followed() {
        // `Host *` is the defaults block; an Include there really does apply to
        // everything, so skipping it would lose hosts ssh can resolve.
        let dir = tempfile::tempdir().unwrap();
        config(dir.path(), "extra", "Host from-defaults\n");
        let cfg = config(
            dir.path(),
            "config",
            "Host *\n  Include extra\n\nHost plain\n",
        );
        assert_eq!(aliases(&cfg), ["from-defaults", "plain"]);
    }

    #[test]
    fn an_include_inside_a_match_block_is_not_followed() {
        // A Match condition can be `exec`, which we are certainly not running.
        let dir = tempfile::tempdir().unwrap();
        config(dir.path(), "extra", "Host conditional\n");
        let cfg = config(
            dir.path(),
            "config",
            "Match host prod\n  Include extra\n\nHost plain\n",
        );
        assert_eq!(aliases(&cfg), ["plain"]);
    }

    #[test]
    fn a_config_that_includes_itself_terminates() {
        // Directly, and through a cycle. Either one would otherwise hang the
        // window with no clue why.
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), "config", "Include config\nHost self\n");
        assert_eq!(aliases(&cfg), ["self"]);

        config(dir.path(), "b", "Include a\nHost from-b\n");
        let a = config(dir.path(), "a", "Include b\nHost from-a\n");
        // `from-b` first: an Include is processed where it appears, so included
        // hosts land at that point in the list rather than after everything the
        // including file declares. That is ssh's order and it is what makes a
        // config's grouping survive into the sheet.
        assert_eq!(aliases(&a), ["from-b", "from-a"]);
    }

    #[test]
    fn a_missing_include_is_skipped_and_the_rest_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), "config", "Include not-there\nHost survivor\n");
        assert_eq!(aliases(&cfg), ["survivor"]);
    }

    #[test]
    fn a_multi_component_glob_is_skipped_rather_than_half_expanded() {
        // Documented limitation: a partly-right expansion would list the wrong
        // hosts, which is worse than listing none.
        let dir = tempfile::tempdir().unwrap();
        config(dir.path(), "a/b/deep", "Host deep\n");
        let cfg = config(dir.path(), "config", "Include */b/deep\nHost shallow\n");
        assert_eq!(aliases(&cfg), ["shallow"]);
    }

    // ---- ssh -G --------------------------------------------------------------

    #[test]
    fn resolved_output_is_read_the_way_ssh_prints_it() {
        let out = "host prod\n\
                   hostname prod.example.com\n\
                   user deploy\n\
                   port 2222\n\
                   proxyjump bastion\n\
                   identityfile ~/.ssh/id_ed25519\n\
                   identityfile ~/.ssh/id_rsa\n\
                   serveraliveinterval 0\n";
        let r = parse_resolved(out);
        assert_eq!(r.host_name, "prod.example.com");
        assert_eq!(r.user, "deploy");
        assert_eq!(r.port, 2222);
        assert_eq!(r.proxy_jump.as_deref(), Some("bastion"));
        assert_eq!(r.identity_files.len(), 2);
    }

    #[test]
    fn no_proxy_jump_is_none_and_not_a_host_called_none() {
        // ssh prints the literal string "none" rather than omitting the key,
        // which a naive reader shows to the user as a jump host named "none".
        let r = parse_resolved("hostname h\nport 22\nproxyjump none\n");
        assert_eq!(r.proxy_jump, None);
    }

    #[test]
    fn a_nonsense_port_falls_back_to_22_rather_than_panicking() {
        // The input is another program's stdout. It should not be able to take
        // the window down.
        assert_eq!(parse_resolved("port not-a-number\n").port, 22);
        assert_eq!(parse_resolved("").port, 0, "an absent port stays absent");
    }
}
