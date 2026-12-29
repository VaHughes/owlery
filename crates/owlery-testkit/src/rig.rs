// SPDX-License-Identifier: GPL-3.0-or-later

//! Finding the local SFTP rig, and pointing ssh at it through an arbitrary port.

use std::io;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

pub const RIG_PORT: u16 = 2222;

pub struct Rig {
    pub dir: PathBuf,
    /// The sandbox directory, canonicalised — sftp paths should not rely on the
    /// server resolving `..`.
    pub sandbox: PathBuf,
}

/// `None` (with a reason on stderr) when the rig is not up.
///
/// The TCP probe runs at most once per test binary. A bare connect that closes
/// without authenticating is exactly what OpenSSH's `PerSourcePenalties` punishes,
/// and doing it per test once got the suite banned by its own fixture.
pub fn find() -> Option<Rig> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spike/rig");
    let sandbox = dir.join("sandbox/releases");
    if !dir.join("ssh_config").exists() || !sandbox.is_dir() {
        eprintln!("SKIP: rig not set up — run ./spike/rig/setup.sh");
        return None;
    }
    static LISTENING: OnceLock<bool> = OnceLock::new();
    if !*LISTENING.get_or_init(|| {
        let addr = format!("127.0.0.1:{RIG_PORT}")
            .parse()
            .expect("static addr");
        TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
    }) {
        eprintln!("SKIP: nothing listening on 127.0.0.1:{RIG_PORT} — run ./spike/rig/setup.sh");
        return None;
    }
    Some(Rig {
        dir: dir.canonicalize().ok()?,
        sandbox: sandbox.canonicalize().ok()?,
    })
}

impl Rig {
    pub fn sandbox_path(&self, name: &str) -> String {
        self.sandbox.join(name).to_string_lossy().into_owned()
    }

    /// Write an ssh_config in `into` whose single host alias `rig` reaches the
    /// rig's sshd through `port` — normally a [`crate::chaos::Chaos`] proxy.
    ///
    /// It also writes a matching `known_hosts`, which is the part that is easy to
    /// get wrong: ssh keys host-key entries by `[host]:port`, so the rig's own
    /// entry for `[127.0.0.1]:2222` does not match a proxy on another port, and
    /// strict checking — which the transport forces, deliberately — would reject
    /// the connection. Deriving the entry from the rig's public key keeps the
    /// check real rather than disabling it to make the test pass.
    pub fn ssh_config_via(&self, port: u16, into: &Path) -> io::Result<PathBuf> {
        let host_pub = std::fs::read_to_string(self.dir.join("hostkey.pub"))?;
        let mut parts = host_pub.split_whitespace();
        let keytype = parts.next().unwrap_or_default();
        let keydata = parts.next().unwrap_or_default();

        let known_hosts = into.join("known_hosts");
        std::fs::write(
            &known_hosts,
            format!("[127.0.0.1]:{port} {keytype} {keydata}\n"),
        )?;

        let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
        let config = into.join("ssh_config");
        std::fs::write(
            &config,
            format!(
                "Host rig\n    \
                 HostName 127.0.0.1\n    \
                 Port {port}\n    \
                 User {user}\n    \
                 IdentityFile {id}\n    \
                 IdentitiesOnly yes\n    \
                 UserKnownHostsFile {kh}\n    \
                 StrictHostKeyChecking yes\n    \
                 ServerAliveInterval 1\n    \
                 ServerAliveCountMax 2\n",
                id = self.dir.join("id_spike").display(),
                kh = known_hosts.display(),
            ),
        )?;
        Ok(config)
    }
}
