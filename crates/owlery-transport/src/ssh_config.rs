// SPDX-License-Identifier: GPL-3.0-or-later

//! Which config file we tell `ssh` to read, and why we tell it at all.
//!
//! Every `ssh` this crate spawns used to pass `-F` only when the caller had
//! named a file, and otherwise said nothing — letting ssh find
//! `~/.ssh/config` by itself, which is what it would do anyway. That is true
//! of what ssh *reads*. It is not true of how ssh *checks* what it reads, and
//! the difference cost a working daemon.
//!
//! **The failure.** OpenSSH permission-checks the user config it finds on its
//! own, and that check extends to everything that file's search pulls in —
//! including the system drop-ins under `/etc/ssh/ssh_config.d/`. The rule is
//! OpenSSH's own: a config file must be owned by root or by you, and must not
//! be writable by group or other. A root-owned `644` drop-in passes it
//! everywhere a person would ever look.
//!
//! It does not pass inside `owlery-daemon.service`. That is a systemd **user**
//! unit, and an unprivileged user manager cannot bind-mount, so it implements
//! `ProtectSystem=` and the other `Protect*` directives with a *user
//! namespace*. Inside one, uid 0 has no mapping and root-owned files stat as
//! `nobody` (65534) — the same inode, the same mode, a different owner. So
//! OpenSSH sees a config file owned by neither root nor the user, and does
//! what it should: it refuses, with
//! `Bad owner or permissions on /etc/ssh/ssh_config.d/…`, during config
//! parsing and therefore before it has looked at a hostname. Every connection
//! fails, whatever host it was for, and the message names a file that is
//! perfectly correct on disk.
//!
//! **Why passing `-F` fixed it, and what it cost.** `-F` makes ssh read the
//! named file *instead of* both the user config and `/etc/ssh/ssh_config`, so
//! the drop-ins that failed the check were simply no longer read — and nor
//! was anything else in the system config. This module used to say the system
//! config was still read; `man ssh` and `ssh -G` both say otherwise
//! (2026-12-09). [`apply`] now brings it back through a private mirror, because
//! the check applies to every *included* file too, so naming the system config
//! from our own file fails inside the sandbox exactly as the search did.
//!
//! **Why this is not only a workaround.** A daemon that acts on somebody's
//! behalf should be able to say which config defined the host it connected to.
//! Until now the window read `~/.ssh/config` to list hosts while the daemon's
//! ssh went looking for a config of its own; nothing made those the same file,
//! and nothing would have told anyone if they were not. It is also what makes
//! the behaviour testable at all — `$HOME` moves this, and does not move
//! OpenSSH's own search, which uses the passwd entry.
//!
//! **What is deliberately still ssh's job.** A user config that ssh would
//! refuse is left for ssh to refuse: [`Choice::SshDecides`] passes no `-F`, so
//! the check happens exactly where it always did and the user gets OpenSSH's
//! own wording. Taking that over would mean this crate deciding whose ssh
//! config is trustworthy, which is not a thing it should be the authority on.

use std::path::{Path, PathBuf};

/// What we know about the user's own config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserConfig {
    pub path: PathBuf,
    /// The uid that owns it, as this process sees it.
    pub owner: u32,
    /// The permission bits, as this process sees it.
    pub mode: u32,
}

/// What to do about `-F` for one `ssh` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// `-F <path>` — read this file as the user config.
    File(PathBuf),
    /// `-F none` — there is no user config, said out loud rather than left to
    /// be discovered. Like every `-F`, this also skips the system config, which
    /// [`apply`] brings back through a mirror (`with_system_config`).
    Absent,
    /// No `-F` at all. What ssh does by itself, refusals included.
    SshDecides,
}

impl Choice {
    /// The argument pair to add, if any.
    #[must_use]
    pub fn args(&self) -> Option<(&'static str, &std::ffi::OsStr)> {
        match self {
            Choice::File(p) => Some(("-F", p.as_os_str())),
            Choice::Absent => Some(("-F", std::ffi::OsStr::new("none"))),
            Choice::SshDecides => None,
        }
    }
}

/// OpenSSH's own rule for a config file it went looking for.
///
/// Transcribed from `readconf.c`: refuse unless the owner is root or the
/// caller, and refuse anything group- or other-writable. Kept as arithmetic on
/// three numbers so it can be tested for the cases that matter without needing
/// a filesystem that can produce them — a file owned by somebody else, or by
/// the `nobody` a user namespace maps root to.
#[must_use]
pub const fn openssh_would_read(owner: u32, mode: u32, me: u32) -> bool {
    (owner == 0 || owner == me) && (mode & 0o022) == 0
}

/// Decide the `-F` for a spawn, given the caller's choice and what the user's
/// own config looks like.
///
/// `me` is this process's uid, which is the number OpenSSH compares against.
#[must_use]
pub fn choose(explicit: Option<&Path>, user: Option<&UserConfig>, me: u32) -> Choice {
    // An explicit file is the caller's decision and is not second-guessed:
    // `OWLERY_SSH_CONFIG` and the rig both arrive this way, and a test rig
    // whose config we quietly declined to use would be a test of nothing.
    if let Some(path) = explicit {
        return Choice::File(path.to_owned());
    }
    match user {
        // The ordinary case, and the one that was broken.
        Some(cfg) if openssh_would_read(cfg.owner, cfg.mode, me) => Choice::File(cfg.path.clone()),
        // There is a config and ssh would turn it down. Hand it back to ssh so
        // the refusal is ssh's, in ssh's words, about the file that deserves
        // it — rather than ours, about a file the user cannot see the problem
        // with.
        Some(_) => Choice::SshDecides,
        // No user config at all. `-F none` rather than silence, because
        // silence is the search, and the search is what fails inside the
        // daemon's sandbox.
        None => Choice::Absent,
    }
}

/// Look at the user's config, if there is one.
///
/// `$HOME` rather than the passwd entry, deliberately: it is what the rest of
/// Owlery means by home, and it is what makes a test able to put a config
/// somewhere. OpenSSH's own search uses the passwd entry and cannot be pointed
/// anywhere — which is half of why this function exists.
#[must_use]
pub fn user_config() -> Option<UserConfig> {
    let path = std::env::var_os("HOME").map(PathBuf::from)?;
    let path = path.join(".ssh").join("config");
    stat(&path)
}

#[cfg(unix)]
fn stat(path: &Path) -> Option<UserConfig> {
    use std::os::unix::fs::MetadataExt;
    // `symlink_metadata` would describe the link; ssh opens the file, so this
    // follows it for the same reason ssh's own `fstat` does.
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(UserConfig {
        path: path.to_owned(),
        owner: meta.uid(),
        mode: meta.mode(),
    })
}

/// This process's uid, for comparing against a config file's owner.
///
/// Read off `/proc/self` rather than called for: the workspace forbids
/// `unsafe_code`, so `getuid(2)` is not available without a dependency whose
/// only job would be one integer. `/proc/self` is owned by the process's real
/// uid, which is the number OpenSSH compares against, and Owlery is
/// Linux-only, so the file is always there.
///
/// Falls back to `$UID` and then to a number that owns nothing, so a
/// `/proc`-less environment degrades to [`Choice::SshDecides`] — today's
/// behaviour — rather than to a wrong answer about who owns a config file.
#[must_use]
pub fn me() -> u32 {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = std::fs::metadata("/proc/self") {
        return meta.uid();
    }
    std::env::var("UID")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(u32::MAX)
}

/// Add the right `-F` to a command that is about to run `ssh`.
///
/// One function so the four places that spawn ssh cannot drift apart about
/// it — the host-key probe, the `known_hosts` lookup, `ssh -G` resolution and
/// the transport's own session all have to agree on which config defined a
/// host, or the window checks one file's idea of it and the daemon connects by
/// another's.
pub fn apply(cmd: &mut tokio::process::Command, explicit: Option<&Path>) {
    let choice = choose(explicit, user_config().as_ref(), me());
    // An explicit file is the caller's whole config, by design (the rig's
    // tests must not depend on this machine's /etc). Otherwise the system
    // config is brought back in through the mirror, because `-F` alone skips
    // it (see `with_system_config`).
    let choice = match (explicit, &choice) {
        (None, Choice::File(_) | Choice::Absent) => {
            with_system_config(&choice).map_or(choice, Choice::File)
        }
        _ => choice,
    };
    if let Some((flag, value)) = choice.args() {
        cmd.arg(flag).arg(value);
    }
}

/// The system config, as OpenSSH would have read it.
const SYSTEM_CONFIG: &str = "/etc/ssh/ssh_config";

/// Where relative `Include`s in the system config are resolved, as OpenSSH
/// does.
const SYSTEM_DIR: &str = "/etc/ssh";

/// Keepalives, last, so they are only defaults: ssh keeps the first value it
/// reads for each option, so the user's config and the system's still win.
///
/// Without one, ssh sends nothing while waiting for data, so a link that died
/// silently (a suspend, a changed network, a NAT that forgot the mapping) left
/// a transfer waiting on TCP for hours, deaf to Pause and Cancel, with every
/// job behind it waiting too (2026-12-09). Fifteen seconds, three misses: a
/// dead link is noticed in under a minute and retried.
const KEEPALIVE_DEFAULTS: &str = "Host *\n  ServerAliveInterval 15\n  ServerAliveCountMax 3\n";

/// OpenSSH's own limit on nested `Include`s (`READCONF_MAX_DEPTH`).
const MAX_DEPTH: usize = 16;

/// A config for `-F` that reads what ssh reads without one: the user's
/// config, then the system's.
///
/// **Why this exists.** `-F` makes ssh skip `/etc/ssh/ssh_config` entirely,
/// drop-ins and all — not, as this module once said, only the user config's
/// search. Owlery passes `-F` for the reason the module docs give, so every
/// connection silently ignored the system's keepalives, proxies and crypto
/// policy, and connected differently from `ssh host` (2026-12-09).
///
/// **Why a mirror rather than `Include /etc/ssh/ssh_config`.** OpenSSH
/// permission-checks every included file, and inside the daemon's systemd
/// sandbox root-owned files appear to belong to `nobody`, so including the
/// system config directly fails exactly as the search did. The mirror copies
/// the system config, and every file it includes, into a private directory
/// the user owns, rewriting each `Include` to name the copy. ssh then applies
/// its own rules to the same text, in the same order.
///
/// `None` when there is nowhere private to write; the caller then keeps
/// its plain choice, which is what happened before this existed.
fn with_system_config(choice: &Choice) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)?;
    with_system_config_in(choice, &base.join("owlery").join("ssh"))
}

/// [`with_system_config`], writing under `dir`.
fn with_system_config_in(choice: &Choice, dir: &Path) -> Option<PathBuf> {
    let dir = dir.to_path_buf();
    let mirrored = match mirror_system(Path::new(SYSTEM_CONFIG), &dir) {
        Ok(mirrored) => mirrored,
        Err(e) => {
            tracing::warn!("could not mirror the system ssh config: {e}");
            return None;
        }
    };
    let mut body = String::from(
        "# Written by Owlery before every ssh it runs; changes here are lost.\n\
         # The user's config, then the system's, as ssh reads them without -F.\n",
    );
    if let Choice::File(user) = choice {
        body.push_str(&format!("Include {}\n", quoted(user)));
    }
    if let Some(system) = mirrored {
        body.push_str(&format!("Include {}\n", quoted(&system)));
    }
    body.push_str(KEEPALIVE_DEFAULTS);
    let wrapper = dir.join("config");
    match write_private(&wrapper, body.as_bytes()) {
        Ok(()) => Some(wrapper),
        Err(e) => {
            tracing::warn!("could not write the ssh config wrapper: {e}");
            None
        }
    }
}

/// Copy `config`, and everything it includes, under `dir`. Returns the copy
/// of `config`, or `None` when there is no system config to copy.
fn mirror_system(config: &Path, dir: &Path) -> std::io::Result<Option<PathBuf>> {
    std::fs::create_dir_all(dir)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    mirror_file(config, dir, 0)
}

fn mirror_file(file: &Path, dir: &Path, depth: usize) -> std::io::Result<Option<PathBuf>> {
    if depth > MAX_DEPTH {
        return Ok(None);
    }
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let Some(args) = include_args(line) else {
            out.push_str(line);
            out.push('\n');
            continue;
        };
        let mut copies = Vec::new();
        for arg in args {
            for found in expand(&arg) {
                if let Some(copy) = mirror_file(&found, dir, depth + 1)? {
                    copies.push(quoted(&copy));
                }
            }
        }
        // An Include that matches nothing is not an error to ssh either.
        if !copies.is_empty() {
            out.push_str(&format!("Include {}\n", copies.join(" ")));
        }
    }
    let copy = dir.join(file.strip_prefix("/").unwrap_or(file));
    write_private(&copy, out.as_bytes())?;
    Ok(Some(copy))
}

/// The arguments of an `Include` line, or `None` for any other line.
/// OpenSSH's keyword is case-insensitive and may be followed by `=`.
fn include_args(line: &str) -> Option<Vec<String>> {
    let line = line.trim_start();
    let (keyword, rest) = line
        .split_once(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or((line, ""));
    if !keyword.eq_ignore_ascii_case("include") {
        return None;
    }
    let rest = rest.trim_start().strip_prefix('=').unwrap_or(rest);
    Some(split_args(rest))
}

/// Whitespace-separated arguments, with double quotes grouping, as ssh's
/// `argv_split` reads them for `Include`.
fn split_args(text: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let (mut quoted, mut any) = (false, false);
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            '#' if !quoted && !any && current.is_empty() => break,
            c if c.is_whitespace() && !quoted => {
                if any || !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                    any = false;
                }
            }
            c => current.push(c),
        }
    }
    if any || !current.is_empty() {
        args.push(current);
    }
    args
}

/// The files an `Include` argument names, sorted as `glob(3)` sorts them.
/// Relative paths are under `/etc/ssh`, as OpenSSH resolves them for the
/// system config; `~` and `..` are refused (see the body). Wildcards are honoured in the last component, which is
/// where every distribution puts them (`ssh_config.d/*.conf`).
fn expand(arg: &str) -> Vec<PathBuf> {
    // `~` means nothing in the system config, which belongs to no user, and
    // OpenSSH does not expand it there. Nor is a `..` followed: the copy is
    // named after the path, and `..` would put it outside the mirror.
    if arg.starts_with('~')
        || Path::new(arg)
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Vec::new();
    }
    let path = if arg.starts_with('/') {
        PathBuf::from(arg)
    } else {
        Path::new(SYSTEM_DIR).join(arg)
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    if !name.contains(['*', '?']) {
        return vec![path];
    }
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| !n.starts_with('.') && wildcard(n, name))
        })
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// `*` and `?` against one file name.
fn wildcard(name: &str, pattern: &str) -> bool {
    let (name, pattern): (Vec<char>, Vec<char>) =
        (name.chars().collect(), pattern.chars().collect());
    // Iterative, with one backtrack point: linear, whatever the pattern.
    let (mut n, mut p) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some('?') => {
                n += 1;
                p += 1;
            }
            Some(&c) if c == name[n] => {
                n += 1;
                p += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    p = sp + 1;
                    n = sn + 1;
                    star = Some((sp, sn + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

fn quoted(path: &Path) -> String {
    format!("\"{}\"", path.display())
}

/// Write `body` to `path`, mode 0600, by renaming a finished copy into place:
/// several ssh processes start at once, and none may read half a file.
fn write_private(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(body)?;
    drop(file);
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 1000;
    const ROOT: u32 = 0;
    /// What a user namespace maps an unmapped root-owned file to.
    const NOBODY: u32 = 65534;

    fn mine(mode: u32) -> UserConfig {
        UserConfig {
            path: PathBuf::from("/home/u/.ssh/config"),
            owner: ME,
            mode,
        }
    }

    #[test]
    fn openssh_accepts_root_and_you_and_nothing_else() {
        assert!(openssh_would_read(ROOT, 0o644, ME));
        assert!(openssh_would_read(ME, 0o600, ME));
        // The case this whole module exists for: inside a user namespace a
        // root-owned file stats as `nobody`, and OpenSSH cannot tell that from
        // a file somebody else owns.
        assert!(!openssh_would_read(NOBODY, 0o644, ME));
        assert!(!openssh_would_read(1001, 0o644, ME));
    }

    #[test]
    fn openssh_refuses_anything_others_can_write() {
        assert!(!openssh_would_read(ME, 0o660, ME), "group-writable");
        assert!(!openssh_would_read(ME, 0o606, ME), "world-writable");
        assert!(!openssh_would_read(ROOT, 0o666, ME));
        // Readable by everyone is fine; it is writing that matters.
        assert!(openssh_would_read(ME, 0o644, ME));
    }

    #[test]
    fn an_explicit_file_is_used_as_given() {
        // OWLERY_SSH_CONFIG and the test rig arrive here, and neither is
        // second-guessed — including when the user's own config is one ssh
        // would refuse, which has nothing to do with the file that was named.
        let rig = PathBuf::from("/rig/ssh_config");
        assert_eq!(
            choose(Some(&rig), None, ME),
            Choice::File(rig.clone()),
            "no user config"
        );
        assert_eq!(
            choose(Some(&rig), Some(&mine(0o666)), ME),
            Choice::File(rig),
            "and an unreadable user config is beside the point"
        );
    }

    #[test]
    fn the_ordinary_case_names_the_users_own_config() {
        // The regression this fixes: with no explicit file we used to pass
        // nothing, and ssh went looking — which is the path that carries the
        // permission check onto the system drop-ins.
        let cfg = mine(0o600);
        assert_eq!(
            choose(None, Some(&cfg), ME),
            Choice::File(PathBuf::from("/home/u/.ssh/config"))
        );
    }

    #[test]
    fn no_user_config_says_so_rather_than_saying_nothing() {
        // Silence means the search, and the search is what fails inside the
        // daemon's sandbox. `-F none` reads the same files without it.
        assert_eq!(choose(None, None, ME), Choice::Absent);
        assert_eq!(
            Choice::Absent.args().map(|(f, v)| (f, v.to_owned())),
            Some(("-F", std::ffi::OsString::from("none")))
        );
    }

    #[test]
    fn a_config_ssh_would_refuse_is_left_for_ssh_to_refuse() {
        // Not ours to overrule in either direction. Passing `-F` would make us
        // read a file ssh had judged unsafe; refusing it ourselves would put
        // our wording on somebody else's rule.
        assert_eq!(choose(None, Some(&mine(0o666)), ME), Choice::SshDecides);
        assert_eq!(choose(None, Some(&mine(0o620)), ME), Choice::SshDecides);
        assert_eq!(Choice::SshDecides.args(), None, "no -F at all");
    }

    #[test]
    fn a_root_owned_user_config_is_still_read() {
        // Unusual but legitimate, and OpenSSH allows it, so the rule is
        // transcribed rather than tightened.
        let cfg = UserConfig {
            path: PathBuf::from("/home/u/.ssh/config"),
            owner: ROOT,
            mode: 0o644,
        };
        assert_eq!(
            choose(None, Some(&cfg), ME),
            Choice::File(PathBuf::from("/home/u/.ssh/config"))
        );
    }

    #[test]
    fn include_lines_are_read_the_way_ssh_reads_them() {
        assert_eq!(
            include_args("Include /etc/ssh/ssh_config.d/*.conf"),
            Some(vec!["/etc/ssh/ssh_config.d/*.conf".to_owned()])
        );
        assert_eq!(
            include_args("  include=a.conf \"b c.conf\" # note"),
            Some(vec!["a.conf".to_owned(), "b c.conf".to_owned()])
        );
        assert_eq!(include_args("Host *"), None);
        assert_eq!(include_args("IncludeX a"), None);
        assert!(wildcard("20-keepalive.conf", "*.conf"));
        assert!(!wildcard("20-keepalive.conf.bak", "*.conf"));
        assert!(wildcard("a", "?"));
        assert!(
            expand("../../../etc/passwd").is_empty(),
            "never outside the mirror"
        );
        assert!(
            expand("~/.ssh/extra").is_empty(),
            "no home in the system config"
        );
        assert!(!wildcard("ab", "?"));
    }

    #[test]
    fn the_mirror_keeps_every_include_and_points_it_at_the_copy() {
        let src = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let drop_ins = src.path().join("conf.d");
        std::fs::create_dir(&drop_ins).unwrap();
        std::fs::write(drop_ins.join("20-a.conf"), "ServerAliveInterval 15\n").unwrap();
        std::fs::write(drop_ins.join("10-b.conf"), "Include nested.conf\n").unwrap();
        std::fs::write(drop_ins.join("skip.txt"), "Port 1\n").unwrap();
        let main = src.path().join("ssh_config");
        std::fs::write(
            &main,
            format!(
                "Include {}/*.conf\nHost *\n  SendEnv LANG\n",
                drop_ins.display()
            ),
        )
        .unwrap();

        let copy = mirror_system(&main, out.path()).unwrap().unwrap();
        assert!(copy.starts_with(out.path()));
        let text = std::fs::read_to_string(&copy).unwrap();
        let first = out
            .path()
            .join(drop_ins.join("10-b.conf").strip_prefix("/").unwrap());
        let second = out
            .path()
            .join(drop_ins.join("20-a.conf").strip_prefix("/").unwrap());
        assert!(
            text.starts_with(&format!(
                "Include \"{}\" \"{}\"\n",
                first.display(),
                second.display()
            )),
            "sorted, as glob(3) sorts, and only what matched: {text}"
        );
        assert!(
            text.contains("  SendEnv LANG"),
            "every other line as it was"
        );
        assert_eq!(
            std::fs::read_to_string(&second).unwrap(),
            "ServerAliveInterval 15\n"
        );
        // `nested.conf` is relative, so it is /etc/ssh's, which this test
        // does not own; it does not exist there, and so it is dropped.
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let gone = src.path().join("absent");
        assert_eq!(mirror_system(&gone, out.path()).unwrap(), None);
    }

    #[test]
    fn the_wrapper_reads_what_plain_ssh_reads() {
        // HOME and XDG_RUNTIME_DIR, as they really are: other tests change both.
        let _env = crate::TestEnv::lock();
        // The property that matters, asked of ssh itself: with no `-F`, and
        // with ours, `ssh -G` resolves a host the same way. Plain `-F` with the
        // user's config does not, whenever the system config sets anything.
        let Ok(out) = std::process::Command::new("ssh")
            .args(["-G", "owlery-parity.invalid"])
            .output()
        else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let plain = String::from_utf8_lossy(&out.stdout).into_owned();
        let user = user_config();
        let choice = choose(None, user.as_ref(), me());
        if choice == Choice::SshDecides {
            return; // ssh refuses this user's config either way
        }
        // A directory of the test's own, not the live one the window and the
        // daemon are using.
        let scratch = tempfile::tempdir().unwrap();
        let Some(wrapper) = with_system_config_in(&choice, scratch.path()) else {
            return;
        };
        let ours = std::process::Command::new("ssh")
            .arg("-F")
            .arg(&wrapper)
            .args(["-G", "owlery-parity.invalid"])
            .output()
            .unwrap();
        assert!(
            ours.status.success(),
            "{}",
            String::from_utf8_lossy(&ours.stderr)
        );
        // Everything but the keepalives, which are ours only where neither
        // config set them.
        let set = |text: &str, key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key).map(str::trim).map(str::to_owned))
        };
        let ours = String::from_utf8_lossy(&ours.stdout).into_owned();
        let other = |text: &str| {
            text.lines()
                .filter(|l| !l.starts_with("serveralive"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(other(&ours), other(&plain));
        for key in ["serveraliveinterval ", "serveralivecountmax "] {
            let theirs = set(&plain, key).unwrap_or_default();
            let default = if key.ends_with("interval ") { "0" } else { "3" };
            if theirs != default {
                assert_eq!(set(&ours, key).unwrap_or_default(), theirs, "{key}");
            }
        }
        assert_ne!(
            set(&ours, "serveraliveinterval ").as_deref(),
            Some("0"),
            "never left without a keepalive"
        );
    }
}
