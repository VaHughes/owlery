// SPDX-License-Identifier: GPL-3.0-or-later
//! Which program is calling, for the few methods that must not answer just
//! anyone on the session bus.
//!
//! Two kinds of method hand out power rather than ask for it:
//! `Secrets1.Ask`, which answers with a stored password, and the bridge's
//! `Enable`, `Grant` and `Decide`, which let an agent act. Any process on the
//! session bus could call them, so an agent with a shell could approve its own
//! request with `busctl`, or read a saved password without a dialog
//! (2026-12-09). Each now checks that the caller is one of Owlery's own
//! binaries, installed beside this daemon.
//!
//! The password helper needs more than a name. Anyone can run
//! `owlery-askpass` by hand, with any host in `OWLERY_ASK_TAG`, and read the
//! answer on stdout. So the helper counts only behind ssh launched by this
//! daemon (transfers) or the matching window (browsing).
//!
//! **What this is not.** Every process of this user can still ptrace, kill or
//! replace the daemon, so this does not separate programs that run as the same
//! user. It turns "one `busctl` line" into "attack the daemon", which is the
//! difference between an agent stumbling into the power and an agent setting
//! out to take it.

use std::path::{Path, PathBuf};

use zbus::{fdo, message::Header, Connection};

/// Owlery's programs that may call a guarded method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allowed {
    /// The window (`owlery`).
    Window,
    /// The window, or the helper ssh runs to ask for a password.
    WindowOrAskpass,
}

impl Allowed {
    fn names(self) -> &'static [&'static str] {
        match self {
            Allowed::Window => &["owlery"],
            Allowed::WindowOrAskpass => &["owlery", "owlery-askpass"],
        }
    }
}

// Flatpak's bus reports the proxy PID for each instance. A sandboxed
// systemd user service may see the window's PID but be unable to read
// /proc/PID/exe across user namespaces. Never take either as permission.
//
// In these cases check that the exact zbus sender registered its role,
// and match its bus PID against GTK's GApplication or the transfer service.
// A native registration also identifies the installation so an unrelated
// development build cannot accidentally answer for an installed service.
// Bus names and inode numbers are public. Like the path check, this guards
// against direct calls, it cannot isolate hostile code running as the user.
const APP: &str = "io.owlery.Owlery";

#[derive(Clone, Copy)]
enum Role {
    Window,
    Helper,
}

fn registration(role: Role, sender: &str, native_exe: Option<&Path>) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let name = match role {
        Role::Window => format!("{APP}.Window"),
        Role::Helper => format!("{APP}.Askpass.{}", sender.replace([':', '.'], "_")),
    };
    match native_exe {
        Some(exe) => {
            let md = exe.metadata()?;
            Ok(format!("{name}.f{}_{}", md.dev(), md.ino()))
        }
        None => Ok(name),
    }
}

async fn register(conn: &Connection, role: Role) -> zbus::Result<()> {
    let exe = (!crate::sandbox::in_flatpak()).then_some(Path::new("/proc/self/exe"));
    let sender = conn
        .unique_name()
        .ok_or(zbus::Error::Failure("no bus name".into()))?;
    conn.request_name(registration(role, sender.as_str(), exe)?)
        .await
}

/// Called once by GTK, on the window's shared connection.
pub async fn register_window(conn: &Connection) -> zbus::Result<()> {
    register(conn, Role::Window).await
}

/// Check the ssh ancestry here too, where the parent's executable is
/// visible even when it is hidden from the daemon. Each concurrent helper
/// owns its registration only for the life of its connection.
pub async fn register_helper(conn: &Connection) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("no directory for the password helper")?;
    if !ssh_chain(ancestors(std::process::id()), None, dir) {
        return Err("AccessDenied: not started by Owlery's ssh".into());
    }
    register(conn, Role::Helper)
        .await
        .map_err(|e| format!("could not register Owlery's password helper: {e}"))
}

async fn registered_caller(
    dbus: &fdo::DBusProxy<'_>,
    sender: &str,
    pid: u32,
    allowed: Allowed,
    native_dir: Option<&Path>,
) -> bool {
    let owns = async |role, file: &str| {
        let exe = native_dir.map(|dir| dir.join(file));
        let Ok(name) = registration(role, sender, exe.as_deref()) else {
            return false;
        };
        let Ok(name) = zbus::names::BusName::try_from(name) else {
            return false;
        };
        dbus.get_name_owner(name)
            .await
            .is_ok_and(|owner| owner.as_str() == sender)
    };
    let bus_pid = async |name: &'static str| {
        dbus.get_connection_unix_process_id(name.try_into().ok()?)
            .await
            .ok()
    };
    let window = bus_pid(APP).await;
    if window == Some(pid) && owns(Role::Window, "owlery").await {
        return true;
    }
    if allowed != Allowed::WindowOrAskpass || !owns(Role::Helper, "owlery-askpass").await {
        return false;
    }
    if native_dir.is_none() {
        // The helper must share one of Owlery's two sandbox proxies.
        return window == Some(pid) || bus_pid(crate::BUS_NAME).await == Some(pid);
    }
    // The daemon can inspect its own descendants directly. Only a helper
    // from the other user namespace needs this additional check. Its ssh
    // parent chain must lead to the actual registered GTK process.
    let Some(window) = window else { return false };
    let mut current = pid;
    for depth in 0..10 {
        let Some(parent) = parent_of(current) else {
            return false;
        };
        if parent == window {
            return depth > 0;
        }
        if !std::fs::read_to_string(format!("/proc/{parent}/comm")).is_ok_and(|s| s == "ssh\n") {
            return false;
        }
        current = parent;
    }
    false
}

fn different_user_namespace(pid: u32) -> bool {
    let read = |pid| std::fs::read(format!("/proc/{pid}/uid_map"));
    matches!((read(std::process::id()), read(pid)), (Ok(ours), Ok(theirs)) if ours != theirs)
}

/// Refuse the call unless it comes from one of `allowed`, installed in the
/// same directory as this daemon.
pub async fn check(conn: &Connection, header: &Header<'_>, allowed: Allowed) -> fdo::Result<()> {
    let here = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let refuse = |why: &str| {
        tracing::warn!("refused a call from outside Owlery: {why}");
        // Says where the window has to be. A development window started from
        // `target/debug` against a daemon installed in `~/.local/bin` is
        // Owlery's own window, and "only Owlery's window" told it nothing.
        Err(fdo::Error::AccessDenied(match &here {
            Some(dir) => format!(
                "Only the Owlery window installed beside the transfer daemon ({}) may do this.",
                dir.display()
            ),
            None => "Only Owlery's own window may do this.".to_owned(),
        }))
    };
    // The end-to-end tests answer prompts from the test process itself.
    // Debug builds only: a released daemon cannot be talked out of the check
    // by an environment variable.
    if cfg!(debug_assertions) && std::env::var_os("OWLERY_TEST_ANY_CALLER").is_some() {
        return Ok(());
    }
    let Some(sender) = header.sender() else {
        return refuse("no sender");
    };
    let dbus = fdo::DBusProxy::new(conn).await?;
    let pid = match dbus
        .get_connection_unix_process_id(sender.clone().into())
        .await
    {
        Ok(pid) => pid,
        Err(e) => return refuse(&format!("no process id for {sender}: {e}")),
    };
    if crate::sandbox::in_flatpak() {
        return if registered_caller(&dbus, sender.as_str(), pid, allowed, None).await {
            Ok(())
        } else {
            refuse("unrecognized Flatpak caller")
        };
    }
    let Some(dir) = here.as_deref() else {
        return refuse("this daemon's own path is unknown");
    };
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(exe) if is_ours(&exe, dir, Allowed::Window) => Ok(()),
        Ok(exe) if is_ours(&exe, dir, allowed) => {
            if started_by_ssh(pid, dir) {
                Ok(())
            } else {
                refuse(&format!(
                    "{} was not started by Owlery's ssh",
                    exe.display()
                ))
            }
        }
        Ok(exe) => refuse(&format!("{} is not one of Owlery's", exe.display())),
        Err(e)
            if e.kind() == std::io::ErrorKind::PermissionDenied
                && different_user_namespace(pid)
                && registered_caller(&dbus, sender.as_str(), pid, allowed, Some(dir)).await =>
        {
            Ok(())
        }
        Err(e) => refuse(&format!("cannot see process {pid}: {e}")),
    }
}

/// The window opens its own ssh session before the first job exists. But it
/// can also start unrelated programs (an editor, for instance), so counting
/// every descendant of the window as a password helper would be too broad.
fn started_by_ssh(pid: u32, dir: &Path) -> bool {
    ssh_chain(ancestors(pid), Some(std::process::id()), dir)
}

fn ancestors(pid: u32) -> impl Iterator<Item = (u32, PathBuf)> {
    let mut current = pid;
    std::iter::from_fn(move || {
        current = parent_of(current).filter(|p| *p > 1)?;
        let exe = std::fs::read_link(format!("/proc/{current}/exe")).ok()?;
        Some((current, exe))
    })
}

fn ssh_chain(
    ancestors: impl Iterator<Item = (u32, PathBuf)>,
    daemon: Option<u32>,
    dir: &Path,
) -> bool {
    // ProxyJump can put another ssh between the two. Stop at the first
    // non-ssh ancestor and fail closed on a missing or excessively deep chain.
    for (depth, (pid, exe)) in ancestors.take(10).enumerate() {
        if exe.file_name().is_none_or(|name| name != "ssh") {
            let from_daemon = match daemon {
                Some(id) => pid == id,
                None => exe == dir.join("owlery-daemon"),
            };
            return depth > 0 && (from_daemon || is_ours(&exe, dir, Allowed::Window));
        }
    }
    false
}

/// The parent pid, from `/proc/<pid>/stat`. The command name in field 2 may
/// hold spaces and parentheses, so the fields are read after its last `)`.
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_parent(&stat)
}

fn parse_parent(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Whether `exe` is one of the `allowed` programs in `dir`.
///
/// A binary replaced by an upgrade while it runs reads as `… (deleted)`; it is
/// still the program that was installed there.
fn is_ours(exe: &Path, dir: &Path, allowed: Allowed) -> bool {
    let text = exe.to_string_lossy();
    let exe = PathBuf::from(text.strip_suffix(" (deleted)").unwrap_or(&text));
    exe.parent() == Some(dir)
        && exe
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| allowed.names().contains(&n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_owlerys_own_binaries_beside_the_daemon_count() {
        let dir = Path::new("/usr/bin");
        let ours = |p: &str, a| is_ours(Path::new(p), dir, a);
        assert!(ours("/usr/bin/owlery", Allowed::Window));
        assert!(ours("/usr/bin/owlery (deleted)", Allowed::Window));
        assert!(!ours("/usr/bin/owlery-askpass", Allowed::Window));
        assert!(ours("/usr/bin/owlery-askpass", Allowed::WindowOrAskpass));
        assert!(!ours("/usr/bin/busctl", Allowed::WindowOrAskpass));
        assert!(!ours("/tmp/owlery", Allowed::Window), "a copy elsewhere");
        assert!(!ours("/usr/bin/owlery-cli", Allowed::Window));
    }

    #[test]
    fn only_ssh_from_this_daemon_or_its_window_can_start_the_helper() {
        let dir = Path::new("/opt/owlery");
        let check = |chain: &[(u32, &str)]| {
            ssh_chain(
                chain.iter().map(|(pid, path)| (*pid, PathBuf::from(path))),
                Some(42),
                dir,
            )
        };
        let window = (43, "/opt/owlery/owlery");
        let daemon = (42, "/opt/owlery/owlery-daemon");
        let ssh = (44, "/usr/bin/ssh");
        assert!(check(&[ssh, daemon]));
        assert!(check(&[ssh, window]));
        assert!(check(&[ssh, (45, "/usr/bin/ssh"), window]));
        assert!(!check(&[ssh, (40, "/tmp/owlery")]));
        assert!(!check(&[ssh, (40, "/opt/owlery/owlery-daemon")]));
        assert!(!check(&[ssh, (40, "/usr/bin/editor"), window]));
        assert!(!check(&[(40, "/bin/bash"), daemon]));
        assert!(!check(&[window]));
        assert!(!check(&[ssh]));
        assert!(!check(&[]));
        assert!(!started_by_ssh(1, dir));
    }

    #[test]
    fn a_sandboxed_helper_requires_an_ssh_chain_local_to_our_install() {
        let check = |chain: &[&str]| {
            ssh_chain(
                chain.iter().map(|path| (7, PathBuf::from(path))),
                None,
                Path::new("/app/bin"),
            )
        };
        assert!(check(&["/usr/bin/ssh", "/app/bin/owlery-daemon"]));
        assert!(check(&["/usr/bin/ssh", "/usr/bin/ssh", "/app/bin/owlery"]));
        assert!(!check(&["/usr/bin/ssh", "/tmp/owlery-daemon"]));
        assert!(!check(&["/app/bin/owlery"]));
        assert!(!check(&["/usr/bin/ssh", "/bin/sh", "/app/bin/owlery"]));
        let helper_name = |name| registration(Role::Helper, name, None).unwrap();
        let name = helper_name(":1.103");
        assert_ne!(name, helper_name(":11.03"));
        assert!(zbus::names::WellKnownName::try_from(name).is_ok());
    }

    #[test]
    fn registrations_distinguish_installations_and_roles() {
        let name = |role, exe| registration(role, ":1.103", Some(Path::new(exe))).unwrap();
        let window = name(Role::Window, "/proc/self/exe");
        assert_ne!(window, name(Role::Window, "/bin/sh"));
        assert_ne!(window, name(Role::Helper, "/proc/self/exe"));
        assert_ne!(window, registration(Role::Window, ":1.103", None).unwrap());
        assert!(zbus::names::WellKnownName::try_from(window).is_ok());
        assert!(!different_user_namespace(std::process::id()));
        assert!(!different_user_namespace(u32::MAX));
    }

    #[test]
    fn a_process_name_may_have_spaces_and_parentheses() {
        assert_eq!(parse_parent("42 (owl ery) S 7 42 42 0"), Some(7));
        assert_eq!(parse_parent("42 (a) b) R 9 1"), Some(9));
        assert_eq!(parse_parent("truncated"), None);
    }
}
