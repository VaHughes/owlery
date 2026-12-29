// SPDX-License-Identifier: GPL-3.0-or-later

//! A private session bus for one test, so a test daemon can never meet the
//! developer's real one.
//!
//! **Why this exists.** The daemon tests used to reach their daemon by its
//! well-known name on the *real* session bus. An installed
//! `owlery-daemon.service` owns that name all day. Every
//! test daemon then failed to claim it, and each test talked to the user's own
//! daemon instead of the one it had started. That was found on 2026-11-21 as
//! nine automations named "Scheduled test", "Watched test" and
//! "Guard upload false" in a developer's real `automations.json`, added on at
//! least three separate days and retried every minute for months. The same bus
//! also handed every test daemon the user's Secret Service and notification
//! server.
//!
//! A bus of its own fixes all of that at once. It has **no service activation**
//! (the config names no service directories), so a call that finds nobody
//! fails. It never starts something from the user's
//! `~/.local/share/dbus-1/services`. The socket lives in a scratch directory, and
//! dropping the [`PrivateBus`] kills the bus daemon and removes the socket.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// A `dbus-daemon` running for one test, with its own socket.
pub struct PrivateBus {
    child: Child,
    address: String,
    dir: PathBuf,
}

/// The bus configuration: a session-type bus that anyone (only this user can
/// reach the socket) may own any name on, and that knows no services to start.
fn config(listen_dir: &Path) -> String {
    format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:dir={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
        listen_dir.display()
    )
}

impl PrivateBus {
    /// Starts a bus. Its socket and config go in a fresh directory under the
    /// system temp dir, removed again on drop.
    ///
    /// # Errors
    /// When `dbus-daemon` is missing or does not print an address. Both are
    /// worth failing on: a test that quietly fell back to the real bus would be
    /// the bug this module exists to remove.
    pub fn start() -> io::Result<Self> {
        let dir =
            std::env::temp_dir().join(format!("owlery-bus-{}-{}", std::process::id(), unique()));
        std::fs::create_dir_all(&dir)?;
        let conf = dir.join("bus.conf");
        std::fs::File::create(&conf)?.write_all(config(&dir).as_bytes())?;

        let mut child = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", conf.display()))
            .arg("--nofork")
            .arg("--print-address")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                let _ = std::fs::remove_dir_all(&dir);
                io::Error::new(e.kind(), format!("start dbus-daemon: {e}"))
            })?;

        let mut line = String::new();
        let read =
            BufReader::new(child.stdout.take().expect("stdout was piped")).read_line(&mut line);
        let address = line.trim().to_owned();
        if read.is_err() || address.is_empty() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(&dir);
            return Err(io::Error::other(
                "dbus-daemon started but printed no address",
            ));
        }
        Ok(Self {
            child,
            address,
            dir,
        })
    }

    /// The bus address, for `DBUS_SESSION_BUS_ADDRESS` in a child and for
    /// `zbus::connection::Builder::address` in the test.
    #[must_use]
    pub fn address(&self) -> &str {
        &self.address
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A per-process counter, so two buses started in one test binary never share
/// a directory.
fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}
