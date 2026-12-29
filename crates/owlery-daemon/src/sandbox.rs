// SPDX-License-Identifier: GPL-3.0-or-later

//! Starting the daemon when Owlery runs as a Flatpak.
//!
//! Installed from a distribution package, the daemon is D-Bus activated: the
//! first call to `io.owlery.Daemon` starts it (`io.owlery.Daemon.service`).
//! A Flatpak cannot offer that. Flatpak exports a D-Bus service file only when
//! its name starts with the app ID, and the daemon's name is `io.owlery.Daemon`,
//! not `io.owlery.Owlery.*`. Renaming it would change the bus surface every
//! client, test and script is written against.
//!
//! So under Flatpak the client starts the daemon. It cannot simply run it as a
//! child. Inside a sandbox the app is the child of bubblewrap's init, PID 1 of
//! its own PID namespace, and when the window exits that namespace is torn down
//! with everything in it. A transfer would stop when the window closed, which
//! is the one thing the daemon exists to prevent (invariant 1).
//!
//! The Flatpak portal's `Spawn` starts a command in a *new* sandbox instance of
//! the same app, with the same permissions. Without the watch-bus flag that
//! instance outlives the caller, and the daemon keeps running after the window
//! closes, as a packaged install's does.
//!
//! What a Flatpak still does not get: nothing restarts a daemon that crashed
//! until a window or the CLI next asks for it, and nothing starts it at login,
//! so scheduled automations run only once something has started it.

use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::time::Duration;

use zbus::{Fd, Variant};

use crate::BUS_NAME;

/// Where Flatpak describes the sandbox to the process inside it.
const FLATPAK_INFO: &str = "/.flatpak-info";

/// Ask for the latest installed version of the app, not the one this window
/// was started from: after an update, a daemon started now should be new.
const SPAWN_LATEST_VERSION: u32 = 2;

/// How long a freshly spawned daemon gets to claim its name. Startup reads the
/// queue file and the journal; on a cold disk that is well under a second.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a failure to start the daemon is remembered before trying again.
const RETRY_AFTER: Duration = Duration::from_secs(30);

#[zbus::proxy(
    interface = "org.freedesktop.portal.Flatpak",
    default_service = "org.freedesktop.portal.Flatpak",
    default_path = "/org/freedesktop/portal/Flatpak"
)]
trait FlatpakPortal {
    fn spawn(
        &self,
        cwd_path: &[u8],
        argv: &[&[u8]],
        fds: HashMap<u32, Fd<'_>>,
        envs: HashMap<&str, &str>,
        flags: u32,
        options: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<u32>;
}

/// True inside a Flatpak sandbox.
pub fn in_flatpak() -> bool {
    Path::new(FLATPAK_INFO).exists()
}

/// Make sure a daemon owns `io.owlery.Daemon`, starting one if this process is
/// in a Flatpak and nothing does.
///
/// Outside a Flatpak this does nothing and costs nothing: there, D-Bus
/// activation or the systemd unit starts the daemon, and a client that started
/// one itself would bypass the unit's sandbox. Errors are returned, not
/// swallowed, so the caller can say why transfers are unavailable; a client
/// that gets one still goes on to make its call, whose own error is what the
/// user is shown today.
pub async fn ensure_running(conn: &zbus::Connection) -> Result<(), String> {
    if !in_flatpak() {
        return Ok(());
    }
    // One check at a time. A window opening makes a dozen bus calls at once;
    // unserialised, each would find no daemon and spawn one, and all but the
    // first would start a sandbox only to refuse the name and exit.
    //
    // The lock also holds the last failure. A daemon that cannot start would
    // otherwise cost every queued call a fresh sandbox and the full wait, one
    // after another: two minutes of a frozen window for a dozen calls. Within
    // RETRY_AFTER of a failure the answer is the same failure, at once.
    static STARTING: tokio::sync::Mutex<Option<(tokio::time::Instant, String)>> =
        tokio::sync::Mutex::const_new(None);
    let mut last_failure = STARTING.lock().await;
    let dbus = zbus::fdo::DBusProxy::new(conn)
        .await
        .map_err(|e| format!("could not ask the session bus about the daemon: {e}"))?;
    let name = zbus::names::BusName::try_from(BUS_NAME).map_err(|e| e.to_string())?;
    // A bus that cannot answer is not evidence that the daemon is missing.
    if dbus
        .name_has_owner(name.clone())
        .await
        .map_err(|e| format!("could not ask the session bus about the daemon: {e}"))?
    {
        *last_failure = None;
        return Ok(());
    }
    if let Some((when, why)) = last_failure.as_ref() {
        if when.elapsed() < RETRY_AFTER {
            return Err(why.clone());
        }
    }
    let result = start(conn, &dbus, name).await;
    *last_failure = result
        .as_ref()
        .err()
        .map(|why| (tokio::time::Instant::now(), why.clone()));
    result
}

async fn start(
    conn: &zbus::Connection,
    dbus: &zbus::fdo::DBusProxy<'_>,
    name: zbus::names::BusName<'_>,
) -> Result<(), String> {
    spawn(conn).await?;

    // Polled rather than watched: a second window may spawn a daemon at the
    // same moment, and whichever of the two wins the name, it is the name being
    // owned that matters. Ten checks a second for at most ten seconds.
    let deadline = tokio::time::Instant::now() + CLAIM_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if dbus.name_has_owner(name.clone()).await.unwrap_or(false) {
            return Ok(());
        }
    }
    Err(format!(
        "started the transfer daemon, but it did not appear on the bus within {} seconds",
        CLAIM_TIMEOUT.as_secs()
    ))
}

async fn spawn(conn: &zbus::Connection) -> Result<(), String> {
    let exe = daemon_path()?;
    let argv_owned = [bytestring(exe.as_os_str())];
    let argv: Vec<&[u8]> = argv_owned.iter().map(Vec::as_slice).collect();
    let cwd = bytestring(std::ffi::OsStr::new("/"));

    // /dev/null on all three. Spawned with no descriptors at all, the first
    // file the daemon opened would land on 0, 1 or 2 and its log would be
    // written into it. Not our stderr either: the daemon outlives us, and
    // holding the write end of `owlery-cli ... 2>&1 | grep` would keep that
    // pipe open, so the reader would never see it end.
    let null: OwnedFd = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
        .map_err(|e| format!("could not open /dev/null: {e}"))?
        .into();
    let mut fds = HashMap::new();
    for fd in 0u32..3 {
        fds.insert(fd, Fd::from(null.as_fd()));
    }

    let portal = FlatpakPortalProxy::new(conn)
        .await
        .map_err(|e| format!("could not reach the Flatpak portal: {e}"))?;
    let pid = portal
        .spawn(
            &cwd,
            &argv,
            fds,
            HashMap::new(),
            SPAWN_LATEST_VERSION,
            HashMap::new(),
        )
        .await
        .map_err(|e| format!("the Flatpak portal would not start the transfer daemon: {e}"))?;
    tracing::info!(pid, "started owlery-daemon in its own sandbox instance");
    Ok(())
}

/// The daemon beside the running executable: `/app/bin` in a Flatpak.
fn daemon_path() -> Result<std::path::PathBuf, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("could not find our own program: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "our own program has no directory".to_owned())?;
    Ok(dir.join("owlery-daemon"))
}

/// The portal's `ay` arguments are C strings: the bytes, then a NUL.
fn bytestring(s: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_strings_are_nul_terminated_and_keep_their_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let odd = std::ffi::OsStr::from_bytes(b"/app/bin/\xffowlery");
        assert_eq!(bytestring(odd), b"/app/bin/\xffowlery\0");
        assert_eq!(bytestring(std::ffi::OsStr::new("")), b"\0");
    }

    #[test]
    fn the_daemon_is_looked_for_beside_this_program() {
        let path = daemon_path().unwrap();
        assert_eq!(path.file_name().unwrap(), "owlery-daemon");
        assert_eq!(path.parent(), std::env::current_exe().unwrap().parent());
    }

    #[tokio::test]
    async fn outside_a_flatpak_nothing_is_started() {
        // The guard that keeps a packaged install's daemon inside its systemd
        // sandbox: only a Flatpak may start one itself. On a private bus with
        // no portal, any attempt to start one would come back as an error.
        if in_flatpak() {
            return;
        }
        let bus = owlery_testkit::bus::PrivateBus::start().unwrap();
        let conn = zbus::connection::Builder::address(bus.address())
            .build()
            .await
            .unwrap();
        ensure_running(&conn).await.unwrap();
    }
}
