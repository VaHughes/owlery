// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end tests: the real daemon binary, a real session bus, and the local
//! SFTP rig from `spike/rig/setup.sh`.
//!
//! These prove the promise the daemon exists to keep — enqueue over D-Bus, watch
//! the job run to `done`, find the bytes on disk — through the same interface the
//! GTK window will use. The skip policy matches `owlery-transport/tests/rig.rs`:
//! CI has no rig, so every test passes with an eprintln when the rig is down,
//! because a red CI nobody can fix from CI trains people to ignore red.

use futures::StreamExt as _;
use owlery_daemon::service::{JobView, OperationView};
use owlery_daemon::BUS_NAME;
use owlery_testkit::bus::PrivateBus;
use std::fs;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How long a job gets to reach a terminal state before the test declares the
/// queue stuck. Generous, because the rig is loopback but the machine may not be
/// idle — a flaky timeout would blame the engine for a busy laptop.
const JOB_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the daemon gets to claim its bus name after spawning.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

/// Serializes the tests. Each daemon has a private bus of its own
/// (`owlery_testkit::bus`), so the bus name no longer collides. But every test
/// shares the rig's one sshd and its sandbox, and some assert on what is in
/// that sandbox, so two at once would fail for reasons unrelated to the code
/// under test.
///
/// A tokio mutex rather than `std::sync`, for two reasons: the guard is held
/// across `.await`s, and a tokio mutex does not poison — one test's panic must
/// not cascade into "poisoned lock" failures in every test after it.
static BUS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Client-side view of `io.owlery.Queue1`. Only the methods the tests call —
/// the wire format is the daemon's compatibility promise, and typing it here
/// (rather than dynamic `call`) means a signature drift fails loudly at
/// deserialize time. The strings are literals because attribute macros cannot
/// read consts; they mirror `owlery_daemon::{BUS_NAME, OBJECT_PATH}`.
#[zbus::proxy(
    interface = "io.owlery.Queue1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Queue {
    fn enqueue(&self, direction: &str, host: &str, local: &str, remote: &str) -> zbus::Result<u64>;
    fn enqueue_move(
        &self,
        direction: &str,
        host: &str,
        local: &str,
        remote: &str,
    ) -> zbus::Result<u64>;
    fn enqueue_remove_dir(&self, side: &str, host: &str, path: &str) -> zbus::Result<u64>;
    fn list(&self) -> zbus::Result<Vec<JobView>>;
    fn cancel(&self, id: u64) -> zbus::Result<()>;
    fn cancel_pending(&self, id: u64) -> zbus::Result<()>;
    fn cancel_all(&self) -> zbus::Result<u32>;
    fn retry(&self, id: u64) -> zbus::Result<()>;
    fn pause(&self, id: u64) -> zbus::Result<()>;
    fn resume(&self, id: u64) -> zbus::Result<()>;

    /// The push half of the interface. Declared on the daemon since the first
    /// commit and, until the window needed it, never actually emitted — so this
    /// proxy method existed and would have waited for ever.
    #[zbus(signal)]
    fn queue_changed(&self) -> zbus::Result<()>;
}

/// The history half: what happened, and putting it back.
#[zbus::proxy(
    interface = "io.owlery.History1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait History {
    fn recent_operations(&self, limit: u32) -> zbus::Result<Vec<OperationView>>;
    fn diff_version(&self, id: u64) -> zbus::Result<String>;
    fn undo(&self, id: u64) -> zbus::Result<u64>;
    fn kept_bytes(&self) -> zbus::Result<u64>;
}

/// Changing what is on a machine: delete, rename, new folder.
#[zbus::proxy(
    interface = "io.owlery.Files1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Files {
    fn delete(&self, side: &str, host: &str, path: &str) -> zbus::Result<u64>;
    fn remove_dir(&self, side: &str, host: &str, path: &str) -> zbus::Result<u64>;
    fn rename(&self, side: &str, host: &str, from: &str, to: &str) -> zbus::Result<u64>;
    fn make_dir(&self, side: &str, host: &str, path: &str) -> zbus::Result<u64>;
}

/// The credential half. The window normally answers these; here the test does.
#[zbus::proxy(
    interface = "io.owlery.Secrets1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Secrets {
    fn provide_secret(&self, id: u64, secret: &str, remember: bool) -> zbus::Result<()>;
    fn forget_secret(&self, tag: &str) -> zbus::Result<bool>;

    #[zbus(signal)]
    fn secret_needed(&self, id: u64, tag: &str, prompt: &str) -> zbus::Result<()>;

    fn remembered(&self) -> zbus::Result<u32>;
    fn pending(&self) -> zbus::Result<Vec<u64>>;
}

/// Editing a remote file in place.
#[zbus::proxy(
    interface = "io.owlery.Edit1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Edit {
    fn reload(&self, id: u64) -> zbus::Result<(u64, String)>;
    fn begin(&self, host: &str, remote: &str) -> zbus::Result<(u64, String)>;
    fn end(&self, id: u64) -> zbus::Result<String>;
    fn list(&self) -> zbus::Result<Vec<owlery_daemon::service::EditView>>;

    #[zbus(signal)]
    fn edits_changed(&self) -> zbus::Result<()>;
}

struct Rig {
    ssh_config: PathBuf,
    /// The rig sandbox as seen by the "remote" server — same machine, so it is
    /// a local path, which also lets the tests verify uploads with plain
    /// `fs::metadata` instead of a second SFTP session.
    sandbox: String,
}

/// `None` (with a reason on stderr) when the rig is not up — same detection as
/// `owlery-transport/tests/rig.rs`: the generated ssh_config exists and
/// something listens on 2222.
fn rig() -> Option<Rig> {
    // Resolved from this crate's own location so the test carries no absolute
    // paths from whoever's machine ran it last.
    let rig_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spike/rig");
    let ssh_config = rig_dir.join("ssh_config");
    let sandbox = rig_dir.join("sandbox/releases");
    if !ssh_config.exists() || !sandbox.is_dir() {
        eprintln!("SKIP: rig not set up — run ./spike/rig/setup.sh");
        return None;
    }
    // Probe once for the whole test binary, not once per test: a bare TCP
    // connect that closes without authenticating is exactly what OpenSSH 9.8+'s
    // PerSourcePenalties punishes, and a per-test probe once got the transport
    // harness banned by its own fixture.
    static LISTENING: OnceLock<bool> = OnceLock::new();
    if !*LISTENING.get_or_init(|| {
        let addr = "127.0.0.1:2222".parse().expect("static addr");
        TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
    }) {
        eprintln!("SKIP: nothing listening on 127.0.0.1:2222 — run ./spike/rig/setup.sh");
        return None;
    }
    let ssh_config = ssh_config
        .canonicalize()
        .expect("ssh_config exists, so it canonicalizes");
    let sandbox = sandbox
        .canonicalize()
        .expect("sandbox exists, so it canonicalizes");
    Some(Rig {
        ssh_config,
        sandbox: sandbox.to_string_lossy().into_owned(),
    })
}

/// The daemon under test, killed on drop.
///
/// The kill must happen on *every* exit path, including a failed assertion: a
/// leaked daemon keeps the bus name, and then every later `cargo test` run
/// fails with "another owlery-daemon already owns the name" — a failure that
/// looks like a daemon bug and is actually a test hygiene bug.
/// How a spawned daemon learns about hosts.
///
/// Two shapes, and the difference is not cosmetic. `Env` makes the daemon pass
/// `ssh -F <file>`; `UserHome` makes it find `$HOME/.ssh/config` the way it
/// does on a desktop, which is the path that carries OpenSSH's permission
/// check onto the system drop-ins in `/etc/ssh/ssh_config.d/`. Inside the
/// systemd **user** unit's namespace those drop-ins stat as `nobody`, ssh
/// refuses them, and every connection fails before a hostname is looked at.
///
/// Every test in this file used `Env` until 2026-09-16, so the suite was green
/// while the installed daemon could not connect to anything at all.
#[derive(Clone, Copy)]
enum Ssh<'a> {
    /// `OWLERY_SSH_CONFIG=<path>`.
    Env(&'a Path),
    /// No env var; this file copied to the scratch `$HOME/.ssh/config`.
    UserHome(&'a Path),
}

struct Daemon {
    child: Child,
    log: PathBuf,
    /// Held so the scratch state/home directory outlives the process using it.
    _scratch: tempfile::TempDir,
    /// This daemon's own session bus: see `owlery_testkit::bus` for why it never
    /// uses the real one. Dropped after `child` is killed, in `Drop`.
    bus: PrivateBus,
}

impl Daemon {
    fn spawn(rig: &Rig) -> Self {
        Self::spawn_with_config(rig, &rig.ssh_config)
    }

    /// Spawn with the user's snapshot ceiling set to `mb`.
    ///
    /// Zero means keep nothing, which is a setting a real user can choose — so
    /// the "this cannot be undone" path is exercised through the same code a
    /// person would reach, not through a mock of it.
    fn spawn_keeping(rig: &Rig, mb: u64) -> Self {
        Self::spawn_with_settings(
            rig,
            &format!(r#"{{"theme":"system","save_passwords":true,"keep_replaced_mb":{mb}}}"#),
        )
    }

    /// A daemon reading exactly this settings file, and nothing of the
    /// developer's — the harness sets `XDG_CONFIG_HOME`, so the file is the
    /// only one it can see.
    ///
    /// (See [`Ssh`] for the other axis: how the daemon is told about hosts.)
    fn spawn_with_settings(rig: &Rig, settings: &str) -> Self {
        Self::spawn_inner(Ssh::Env(&rig.ssh_config), Some(settings))
    }

    /// Spawn pointed at a specific ssh config, for tests that need a host the
    /// rig's own config does not define.
    fn spawn_with_config(_rig: &Rig, ssh_config: &Path) -> Self {
        Self::spawn_inner(Ssh::Env(ssh_config), None)
    }

    /// Spawn the way a desktop actually runs it: **no `OWLERY_SSH_CONFIG`**,
    /// the hosts defined in `$HOME/.ssh/config` like anybody's.
    ///
    /// Every other test here sets the env var, which makes the daemon pass
    /// `-F` — and `-F` is exactly what was missing in the shape that broke.
    /// A suite in which no test ever runs without it is a suite that cannot
    /// see the common case at all.
    fn spawn_as_a_desktop_does(rig: &Rig) -> Self {
        Self::spawn_inner(Ssh::UserHome(&rig.ssh_config), None)
    }

    fn spawn_inner(ssh: Ssh<'_>, settings: Option<&str>) -> Self {
        let scratch = tempfile::tempdir().expect("create scratch dir");

        // A scratch HOME so the daemon can never touch the developer's real
        // SSH world or real queue — XDG_STATE_HOME points into the scratch dir
        // too, and wins over HOME for state. Host aliases resolve through
        // OWLERY_SSH_CONFIG below (the daemon passes it as `-F`), which is the
        // same rig config the transport tests use.
        let home = scratch.path().join("home");
        fs::create_dir_all(&home).expect("create scratch home");

        // For `Ssh::UserHome` the rig's config is copied to where a person
        // keeps theirs, and no env var is set. `ssh_config::user_config` reads
        // `$HOME`, so the daemon finds this one and not the developer's —
        // which is the whole reason it reads `$HOME` rather than the passwd
        // entry OpenSSH's own search uses.
        let user_config = match ssh {
            Ssh::UserHome(src) => {
                let dir = home.join(".ssh");
                fs::create_dir_all(&dir).expect("create scratch .ssh");
                let dest = dir.join("config");
                fs::copy(src, &dest).expect("copy the rig config into the scratch home");
                // 0600, or ssh would refuse it and we would be testing the
                // refusal instead of the connection.
                let mut perms = fs::metadata(&dest).expect("stat").permissions();
                std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o600);
                fs::set_permissions(&dest, perms).expect("chmod the scratch config");
                Some(dest)
            }
            Ssh::Env(_) => None,
        };
        let _ = &user_config;

        // XDG_CONFIG_HOME too, not just HOME. It is exported in a desktop
        // session and wins over HOME, so a harness that sets only HOME points
        // the daemon at the developer's real `~/.config` — which for this
        // daemon means the snapshot ceiling under test is whatever the person
        // running the suite happens to have set.
        let config = scratch.path().join("config");
        if let Some(settings) = settings {
            let dir = config.join("owlery");
            fs::create_dir_all(&dir).expect("create scratch config dir");
            fs::write(dir.join("settings.json"), settings).expect("write scratch settings");
        }

        // Both streams to one file: tracing-subscriber writes to stdout, and on
        // a startup refusal the error lands on stderr. A pipe nobody drains
        // could block the daemon; a file cannot, and it is what the failure
        // messages quote.
        let log = scratch.path().join("daemon.log");
        let out = fs::File::create(&log).expect("create daemon log");
        let err = out.try_clone().expect("clone log handle");

        let bus = PrivateBus::start().expect("start a private session bus");

        let mut command = Command::new(env!("CARGO_BIN_EXE_owlery-daemon"));
        match ssh {
            Ssh::Env(path) => {
                command.env("OWLERY_SSH_CONFIG", path);
            }
            // Deliberately unset, not set to something harmless: inheriting it
            // from whoever ran the suite would quietly restore the `-F` this
            // test exists to do without.
            Ssh::UserHome(_) => {
                command.env_remove("OWLERY_SSH_CONFIG");
            }
        }
        let temporary = scratch.path().join("temporary");
        fs::create_dir(&temporary).expect("create private temporary directory");
        let child = command
            .env("HOME", &home)
            .env("TMPDIR", &temporary)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_STATE_HOME", scratch.path().join("state"))
            .env("TZ", "UTC")
            .env("OWLERY_LOG", "debug")
            // These tests answer the daemon's prompts themselves, which a
            // released daemon refuses from anything but its own window.
            .env("OWLERY_TEST_ANY_CALLER", "1")
            .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .spawn()
            .expect("spawn owlery-daemon");

        Self {
            child,
            log,
            _scratch: scratch,
            bus,
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_else(|e| format!("<unreadable daemon log: {e}>"))
    }

    /// A connection to this daemon's private bus, which is the only bus it is on.
    async fn conn(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.bus.address())
            .build()
            .await
            .expect("connect to the private bus")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // SIGKILL rather than a polite shutdown: the queue file is scratch. The
        // private bus goes when the `bus` field drops, right after this.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Waits for the daemon to answer on the bus, then hands back the proxy.
///
/// Polls a real method rather than sleeping a fixed duration: startup is
/// "connect, publish, claim the name", and only a successful call proves all
/// three happened. A child that exits during the wait is reported with its log
/// — the usual cause is a developer's real daemon already holding the name.
async fn client(daemon: &mut Daemon) -> QueueProxy<'static> {
    let conn = daemon.conn().await;
    let proxy = QueueProxy::new(&conn).await.expect("build proxy");

    let deadline = Instant::now() + READY_TIMEOUT;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        if let Some(status) = daemon.child.try_wait().expect("check daemon child") {
            panic!(
                "owlery-daemon exited during startup ({status}). Its log:\n{}",
                daemon.log()
            );
        }
        match proxy.list().await {
            Ok(_) => return proxy,
            Err(e) => last_err = e.to_string(),
        }
        tokio::time::sleep(POLL).await;
    }
    panic!(
        "owlery-daemon never answered on {BUS_NAME} within {READY_TIMEOUT:?} \
         (last error: {last_err}) — daemon log:\n{}",
        daemon.log()
    );
}

/// Polls `List` until the job reaches a terminal state ("done" or "failed").
///
/// The caller asserts *which* terminal state, so a job that fails when it
/// should succeed reports the daemon's own `detail` rather than a bare timeout.
/// A timeout here names the state the job was stuck in — "still queued" and
/// "still running" point at different bugs.
async fn wait_until_terminal(proxy: &QueueProxy<'_>, daemon: &Daemon, id: u64) -> JobView {
    let deadline = Instant::now() + JOB_TIMEOUT;
    let mut last_state = String::from("<never listed>");
    while Instant::now() < deadline {
        let jobs = proxy.list().await.expect("list jobs");
        match jobs.into_iter().find(|j| j.id == id) {
            Some(job) if job.state == "done" || job.state == "failed" => return job,
            Some(job) => last_state = job.state,
            None => panic!("job {id} vanished from the queue while still unfinished"),
        }
        tokio::time::sleep(POLL).await;
    }
    panic!(
        "job {id} was still \"{last_state}\" after {JOB_TIMEOUT:?} — the engine never \
         finished it. Daemon log:\n{}",
        daemon.log()
    );
}

#[tokio::test]
async fn an_enqueued_download_completes_and_commits_the_file() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("app.js");
    let id = proxy
        .enqueue(
            "download",
            "spike-direct",
            &local.to_string_lossy(),
            &format!("{}/app.js", rig.sandbox),
        )
        .await
        .expect("enqueue download");

    let job = wait_until_terminal(&proxy, &daemon, id).await;
    assert_eq!(
        job.state,
        "done",
        "download failed: {} — daemon log:\n{}",
        job.detail,
        daemon.log()
    );
    assert!(proxy.cancel_pending(id).await.is_err());
    assert!(proxy.list().await.unwrap().iter().any(|j| j.id == id));
    // setup.sh writes exactly 2_400_000 bytes; the size is the integrity check.
    assert_eq!(
        fs::metadata(&local).expect("downloaded file exists").len(),
        2_400_000
    );
    // The staging rule: bytes land in a `.filepart` and the rename
    // happens only after verification, so a finished job must leave none behind.
    assert!(
        !Path::new(&format!("{}.filepart", local.display())).exists(),
        "a done job must not leave a .filepart beside the file"
    );
}

#[tokio::test]
async fn a_transfer_works_with_no_owlery_ssh_config_at_all() {
    // The shape every real launch has and no test here had. `OWLERY_SSH_CONFIG`
    // makes the daemon pass `ssh -F <file>`; without it the daemon used to pass
    // no `-F`, which sends ssh looking for its own config — and that search is
    // what applies OpenSSH's owner check to `/etc/ssh/ssh_config.d/*.conf`.
    //
    // Inside `owlery-daemon.service` that check fails. It is a systemd *user*
    // unit, so `ProtectSystem=` is implemented with a user namespace, and
    // root-owned files stat as `nobody` inside one. ssh then refuses the
    // drop-in with `Bad owner or permissions on …` while parsing config, before
    // it has looked at a hostname — so every transfer to every host failed, on
    // a machine where the file it names is a perfectly ordinary root-owned 644.
    //
    // This test cannot enter that namespace, and does not need to: what it
    // pins is the thing that made the namespace matter, which is whether the
    // daemon names the config file it means. `ssh_config::choose` holds the
    // rest, and `docs/DEVELOPMENT.md` records the namespace itself.
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn_as_a_desktop_does(&rig);
    let proxy = client(&mut daemon).await;

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("no-env.bin");
    fs::write(&local, vec![b'q'; 4_096]).unwrap();
    let remote = format!(
        "{}/uploads/e2e-noenv-{}.bin",
        rig.sandbox,
        std::process::id()
    );

    let id = proxy
        .enqueue("upload", "spike-direct", &local.to_string_lossy(), &remote)
        .await
        .expect("enqueue upload");

    let job = wait_until_terminal(&proxy, &daemon, id).await;
    let uploaded = fs::metadata(&remote).map(|m| m.len());
    fs::remove_file(&remote).ok();
    assert_eq!(
        job.state,
        "done",
        "a transfer with no OWLERY_SSH_CONFIG failed: {} — daemon log:\n{}",
        job.detail,
        daemon.log()
    );
    assert_eq!(uploaded.expect("uploaded file exists"), 4_096);
}

#[tokio::test]
async fn an_enqueued_upload_completes_and_commits_the_file() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("payload.bin");
    fs::write(&local, vec![b'z'; 300_000]).unwrap();
    // Named per-process so a rerun against a rig that still holds the last
    // run's file cannot produce a false pass.
    let remote = format!("{}/uploads/e2e-{}.bin", rig.sandbox, std::process::id());

    let id = proxy
        .enqueue("upload", "spike-direct", &local.to_string_lossy(), &remote)
        .await
        .expect("enqueue upload");

    let job = wait_until_terminal(&proxy, &daemon, id).await;
    let uploaded = fs::metadata(&remote).map(|m| m.len());
    fs::remove_file(&remote).ok();
    assert_eq!(
        job.state,
        "done",
        "upload failed: {} — daemon log:\n{}",
        job.detail,
        daemon.log()
    );
    assert_eq!(uploaded.expect("uploaded file exists"), 300_000);
    assert!(
        !Path::new(&format!("{remote}.filepart")).exists(),
        "a done job must not leave a .filepart beside the file"
    );
}

#[tokio::test]
async fn a_bad_host_fails_with_a_reason_and_does_not_wedge_the_queue() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    let dir = tempfile::tempdir().unwrap();

    // An alias no ssh config defines: the connect fails, and that must end the
    // job as "failed" with the reason attached — not leave it running forever.
    let bad_local = dir.path().join("never.bin");
    let bad = proxy
        .enqueue(
            "download",
            "spike-no-such-alias",
            &bad_local.to_string_lossy(),
            &format!("{}/index.html", rig.sandbox),
        )
        .await
        .expect("enqueue bad-host download");

    let job = wait_until_terminal(&proxy, &daemon, bad).await;
    assert_eq!(job.state, "failed", "an unresolvable host cannot succeed");
    assert!(
        !job.detail.is_empty(),
        "a failed job must say why — an empty detail is a support ticket"
    );
    assert!(!bad_local.exists(), "a failed download must commit nothing");

    // The queue must survive the failure: one bad job stalling everything
    // behind it is the FileZilla behavior this daemon exists to not have.
    let good_local = dir.path().join("index.html");
    let good = proxy
        .enqueue(
            "download",
            "spike-direct",
            &good_local.to_string_lossy(),
            &format!("{}/index.html", rig.sandbox),
        )
        .await
        .expect("enqueue good download after the failure");

    let job = wait_until_terminal(&proxy, &daemon, good).await;
    assert_eq!(
        job.state,
        "done",
        "the job after a failed one must still run: {} — daemon log:\n{}",
        job.detail,
        daemon.log()
    );
    assert_eq!(fs::metadata(&good_local).unwrap().len(), 4096);
}

#[tokio::test]
async fn cancel_removes_the_job_from_the_list() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("app.js");
    let id = proxy
        .enqueue(
            "download",
            "spike-direct",
            &local.to_string_lossy(),
            &format!("{}/app.js", rig.sandbox),
        )
        .await
        .expect("enqueue download");

    // No settling wait first: cancel is documented as valid in any state, so
    // whether the engine has already picked the job up must not matter.
    proxy.cancel(id).await.expect("cancel");

    let jobs = proxy.list().await.expect("list");
    assert!(
        !jobs.iter().any(|j| j.id == id),
        "a cancelled job must be gone from the list, got {jobs:?}"
    );
}

#[tokio::test]
async fn the_queue_announces_its_own_changes() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    // Subscribe *before* enqueueing. A stream opened afterwards could pass by
    // catching a later progress tick, which would prove nothing about whether
    // enqueue announces anything.
    let mut changes = proxy
        .receive_queue_changed()
        .await
        .expect("subscribe to QueueChanged");

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("app.js");
    let id = proxy
        .enqueue(
            "download",
            "spike-direct",
            &local.to_string_lossy(),
            &format!("{}/app.js", rig.sandbox),
        )
        .await
        .expect("enqueue download");

    // The point of the signal: a client learns without polling.
    tokio::time::timeout(Duration::from_secs(5), changes.next())
        .await
        .expect("enqueue should announce itself within 5s")
        .expect("the signal stream should stay open");

    // ...and keeps announcing. Counting drained signals rather than racing the
    // job: the transfer is 2.4 MB over loopback and can finish before the first
    // `list()` returns, so a count taken inside a polling loop would depend on
    // which won. The stream buffers what we did not read, so draining afterwards
    // sees everything either way.
    let job = wait_until_terminal(&proxy, &daemon, id).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());

    let mut seen = 1;
    while tokio::time::timeout(Duration::from_millis(300), changes.next())
        .await
        .is_ok_and(|s| s.is_some())
    {
        seen += 1;
    }
    // queued -> running -> done is three announcements at minimum, before any
    // progress ticks. Fewer means a state change went out unreported and a
    // client's queue panel would sit on stale rows.
    assert!(
        seen >= 3,
        "only {seen} announcement(s) for a whole transfer; a client would have \
         nothing to redraw fromnothing to redraw from"
    );
}

#[tokio::test]
async fn a_manual_retry_starts_the_attempt_count_over() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    let dir = tempfile::tempdir().unwrap();
    let id = proxy
        .enqueue(
            "download",
            "spike-no-such-alias",
            &dir.path().join("never.bin").to_string_lossy(),
            &format!("{}/index.html", rig.sandbox),
        )
        .await
        .expect("enqueue a job that cannot succeed");

    let job = wait_until_terminal(&proxy, &daemon, id).await;
    assert_eq!(job.state, "failed");
    assert!(
        job.detail.contains("attempt 1"),
        "the first failure should be attempt 1: {}",
        job.detail
    );

    // The point of a manual retry: the count starts again. Without that, a job
    // that had already exhausted MAX_ATTEMPTS would fail once more and give up,
    // which from the outside is indistinguishable from the button not working.
    proxy.retry(id).await.expect("retry");
    let after = wait_until_terminal(&proxy, &daemon, id).await;
    assert_eq!(after.state, "failed", "the host is still unresolvable");
    assert!(
        after.detail.contains("attempt 1"),
        "a retried job should be back at attempt 1, got: {}",
        after.detail
    );
}

#[tokio::test]
async fn cancel_all_stops_the_work_and_keeps_the_record() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    let dir = tempfile::tempdir().unwrap();
    // One that finishes, so there is a record to keep.
    let done = proxy
        .enqueue(
            "download",
            "spike-direct",
            &dir.path().join("index.html").to_string_lossy(),
            &format!("{}/index.html", rig.sandbox),
        )
        .await
        .expect("enqueue");
    let job = wait_until_terminal(&proxy, &daemon, done).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());

    // ...and several that will not, because the host does not resolve.
    let mut pending = Vec::new();
    for i in 0..3 {
        pending.push(
            proxy
                .enqueue(
                    "download",
                    "spike-no-such-alias",
                    &dir.path().join(format!("never{i}.bin")).to_string_lossy(),
                    &format!("{}/index.html", rig.sandbox),
                )
                .await
                .expect("enqueue"),
        );
    }

    let removed = proxy.cancel_all().await.expect("cancel all");
    assert!(
        removed >= 3,
        "should have removed the pending jobs, got {removed}"
    );

    let left = proxy.list().await.expect("list");
    assert!(
        left.iter().all(|j| j.state == "done"),
        "cancel all should leave only finished jobs: {left:?}"
    );
    assert!(
        left.iter().any(|j| j.id == done),
        "the finished job is a record, not work — it must survive"
    );
    for id in pending {
        assert!(!left.iter().any(|j| j.id == id), "job {id} should be gone");
    }
}

/// A key `ssh` cannot use without being told a passphrase.
///
/// The same askpass path a password-authenticated host takes — `ssh` runs
/// `$SSH_ASKPASS` and reads one line — and the only version of it that can be
/// tested against a rig, since the rig's sshd has no account password to offer.
struct LockedKey {
    _dir: tempfile::TempDir,
    config: PathBuf,
    passphrase: &'static str,
}

fn locked_key(rig: &Rig) -> Option<LockedKey> {
    const PASSPHRASE: &str = "hunter2-correct-horse";
    let dir = tempfile::tempdir().ok()?;
    let key = dir.path().join("locked");
    let ok = Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            PASSPHRASE,
            "-C",
            "owlery-e2e",
            "-f",
        ])
        .arg(&key)
        .status()
        .ok()?
        .success();
    if !ok {
        eprintln!("SKIP: could not generate a passphrase-protected key");
        return None;
    }

    // Authorise it on the rig, alongside whatever is already there. The line
    // outlives the test but not the key, which is deleted with the tempdir — so
    // what is left behind is inert, and `spike/rig/setup.sh` rewrites the file
    // anyway.
    let pubkey = fs::read_to_string(key.with_extension("pub")).ok()?;
    let authorized = Path::new(&rig.ssh_config).parent()?.join("authorized_keys");
    let existing = fs::read_to_string(&authorized).unwrap_or_default();
    if !existing.contains(pubkey.trim()) {
        fs::write(&authorized, format!("{existing}{pubkey}")).ok()?;
    }

    // A config that offers only this key, so ssh must ask for the passphrase
    // rather than quietly succeeding with the rig's unencrypted one.
    let config = dir.path().join("ssh_config");
    fs::write(
        &config,
        format!(
            "Host locked\n    HostName 127.0.0.1\n    Port 2222\n    User {}\n\
             \x20   IdentityFile {}\n    IdentitiesOnly yes\n    IdentityAgent none\n\
             \x20   UserKnownHostsFile {}\n    StrictHostKeyChecking accept-new\n",
            std::env::var("USER").unwrap_or_default(),
            key.display(),
            Path::new(&rig.ssh_config)
                .parent()
                .unwrap()
                .join("known_hosts")
                .display(),
        ),
    )
    .ok()?;

    Some(LockedKey {
        _dir: dir,
        config,
        passphrase: PASSPHRASE,
    })
}

#[tokio::test]
async fn ssh_asks_owlery_for_a_passphrase_and_gets_one() {
    let Some(rig) = rig() else { return };
    let Some(locked) = locked_key(&rig) else {
        return;
    };
    let _bus = BUS.lock().await;

    // The daemon points ssh at owlery-askpass; askpass asks the daemon; the
    // daemon asks whoever is listening. Here that is this test, standing in for
    // the window.
    let mut daemon = Daemon::spawn_with_config(&rig, &locked.config);
    let proxy = client(&mut daemon).await;
    let secrets = SecretsProxy::new(proxy.inner().connection())
        .await
        .expect("secrets proxy");
    let mut prompts = secrets
        .receive_secret_needed()
        .await
        .expect("subscribe to prompts");

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("index.html");
    let id = proxy
        .enqueue(
            "download",
            "locked",
            &local.to_string_lossy(),
            &format!("{}/index.html", rig.sandbox),
        )
        .await
        .expect("enqueue");

    // Answer the prompt, exactly as the window would.
    let asked = tokio::time::timeout(Duration::from_secs(20), prompts.next())
        .await
        .expect("ssh should have asked for the passphrase within 20s")
        .expect("the signal stream should stay open");
    let args = asked.args().expect("prompt args");
    assert_eq!(*args.tag(), "locked", "the prompt should name the host");
    assert!(
        args.prompt().to_lowercase().contains("passphrase"),
        "ssh's own words should reach the user: {}",
        args.prompt()
    );
    secrets
        // `false`: the e2e must not write to whoever's keyring is running.
        .provide_secret(*args.id(), locked.passphrase, false)
        .await
        .expect("provide the passphrase");

    let job = wait_until_terminal(&proxy, &daemon, id).await;
    assert_eq!(
        job.state,
        "done",
        "a passphrase-protected key should work once answered: {} — log:\n{}",
        job.detail,
        daemon.log()
    );
    assert_eq!(
        fs::metadata(&local).expect("downloaded").len(),
        4096,
        "and the bytes should actually be there"
    );

    // Remembered for the session, so a queue of ten files asks once — the
    // difference between usable and a dialog per file.
    assert_eq!(secrets.remembered().await.unwrap_or(0), 1);
    assert!(secrets.forget_secret("locked").await.expect("forget"));
    assert_eq!(secrets.remembered().await.unwrap_or(0), 0);
}

/// The FTP rig, if it is listening. Separate from `rig()` because it is a
/// second server on a second port, and a test that only needs the SFTP one
/// should not skip when this one is down.
fn ftp_rig(rig: &Rig) -> Option<PathBuf> {
    if std::net::TcpStream::connect(("127.0.0.1", 2121)).is_err() {
        eprintln!("SKIP: no FTP rig on 127.0.0.1:2121 — run ./spike/rig/setup.sh");
        return None;
    }
    let root = Path::new(&rig.sandbox).parent()?.join("ftp");
    root.is_dir().then_some(root)
}

/// The FTP arm has no `SSH_ASKPASS`, so the daemon asks for the password
/// itself: the question must reach the bus as a `SecretNeeded` like any other,
/// the answer must reach the transport, and the file must land. The host is
/// spelled as an address, which is the one string every store already holds.
#[tokio::test]
async fn an_ftp_upload_asks_for_the_password_over_the_bus_and_lands() {
    let Some(rig) = rig() else { return };
    let Some(ftp_root) = ftp_rig(&rig) else {
        return;
    };
    let _bus = BUS.lock().await;

    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let secrets = SecretsProxy::new(proxy.inner().connection())
        .await
        .expect("secrets proxy");
    let mut prompts = secrets
        .receive_secret_needed()
        .await
        .expect("subscribe to prompts");

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("over-ftp.txt");
    fs::write(&local, b"carried over plain ftp, asked for first\n").unwrap();
    let name = format!("e2e-ftp-{}.txt", std::process::id());
    let landed = ftp_root.join("uploads").join(&name);
    // Typed with the default port and a trailing slash on purpose: what the
    // daemon files the password under is the canonical spelling, not this.
    let host = "ftp://owlery@127.0.0.1:2121/";
    let id = proxy
        .enqueue(
            "upload-new",
            host,
            &local.to_string_lossy(),
            &format!("/ftp/uploads/{name}"),
        )
        .await
        .expect("enqueue upload");

    let asked = tokio::time::timeout(Duration::from_secs(20), prompts.next())
        .await
        .expect("the daemon should have asked for the password within 20s")
        .expect("the signal stream should stay open");
    let args = asked.args().expect("prompt args");
    assert_eq!(
        *args.tag(),
        "ftp://owlery@127.0.0.1:2121",
        "filed under the canonical address"
    );
    assert!(
        args.prompt().contains("owlery") && args.prompt().contains("127.0.0.1"),
        "the prompt names the user and the host: {}",
        args.prompt()
    );
    secrets
        .provide_secret(*args.id(), "owlery", false)
        .await
        .expect("provide the password");

    let job = wait_until_terminal(&proxy, &daemon, id).await;
    let uploaded = fs::read(&landed);
    fs::remove_file(&landed).ok();
    assert_eq!(
        job.state,
        "done",
        "the FTP upload failed: {} — daemon log:\n{}",
        job.detail,
        daemon.log()
    );
    assert_eq!(
        uploaded.expect("the file landed under the FTP root"),
        fs::read(&local).unwrap()
    );
    // Answered once, remembered for the session: a second job to the same
    // address must not ask again.
    assert_eq!(secrets.remembered().await.unwrap_or(0), 1);
    assert!(secrets
        .forget_secret("ftp://owlery@127.0.0.1:2121")
        .await
        .expect("forget"));
}

/// A refused rename leaves the original in place until the next attempt.
#[tokio::test]
async fn a_failed_ftp_overwrite_keeps_the_original_through_retry_and_undo() {
    ftp_overwrite("keep").await;
}

/// Even if the server lost the original, the daemon still owns its snapshot.
#[tokio::test]
async fn a_failed_ftp_overwrite_can_undo_after_the_server_loses_the_original() {
    ftp_overwrite("remove").await;
}

#[tokio::test]
async fn a_hidden_ftp_destination_cannot_be_replaced_as_an_addition() {
    ftp_overwrite("hidden").await;
}

#[tokio::test]
async fn an_unreadable_ftp_destination_cannot_be_replaced_without_a_snapshot() {
    ftp_overwrite("unreadable").await;
}

#[tokio::test]
async fn an_unretained_ftp_replacement_still_checks_the_file_identity() {
    ftp_overwrite("unretained").await;
    ftp_overwrite("interrupt-unretained").await;
}

#[tokio::test]
async fn a_positive_ftp_size_outweighs_a_later_incomplete_listing() {
    ftp_overwrite("conflicting").await;
}

#[tokio::test]
async fn an_ftp_delete_paused_while_checking_size_does_not_remove_the_file() {
    ftp_overwrite("pause-delete").await;
}

#[tokio::test]
async fn pausing_an_ftp_upload_during_the_last_check_leaves_it_paused() {
    ftp_overwrite("pause-replace").await;
}

#[tokio::test]
async fn a_late_ftp_lookup_failure_must_not_restart_a_paused_job() {
    ftp_overwrite("pause-lookup").await;
}

#[tokio::test]
async fn an_ftp_upload_cannot_replace_an_edit_made_while_the_file_was_arriving() {
    ftp_overwrite("edited").await;
    ftp_overwrite("appeared").await;
}

#[tokio::test]
async fn a_lost_ftp_delete_reply_keeps_the_original_and_never_repeats_the_delete() {
    ftp_overwrite("lost-delete").await;
}

#[tokio::test]
async fn a_lost_ftp_upload_reply_must_not_discard_the_previous_version() {
    ftp_overwrite("lost-upload").await;
}

#[tokio::test]
async fn a_paused_ftp_folder_creation_does_not_run_after_the_parent_check() {
    ftp_overwrite("pause-mkdir").await;
}

#[tokio::test]
async fn cancelling_a_paused_ftp_upload_cleans_up_both_private_names_on_reconnect() {
    ftp_overwrite("pause-cleanup").await;
}

#[tokio::test]
async fn restarting_in_the_middle_of_an_ftp_delete_never_deletes_a_new_file() {
    ftp_overwrite("restart-delete").await;
}

#[tokio::test]
async fn a_lost_ftp_move_reply_cannot_remove_another_file_or_replay_the_copy() {
    ftp_overwrite("lost-move").await;
    ftp_overwrite("restart-move").await;
}

#[tokio::test]
async fn restarting_during_ftp_move_verification_keeps_the_local_recovery_copy() {
    ftp_overwrite("restart-verifying-move").await;
}

#[tokio::test]
async fn interrupted_ftp_history_comparison_leaves_no_private_bytes_in_tmpdir() {
    ftp_overwrite("crash-comparison").await;
}

#[tokio::test]
async fn ftp_move_leaves_a_new_owner_of_the_source_path_alone() {
    ftp_overwrite("changed-verifying-move").await;
}

#[tokio::test]
async fn an_ftp_upload_move_keeps_its_source_until_the_published_bytes_match() {
    ftp_overwrite("different-upload-move").await;
}

#[tokio::test]
async fn a_failed_history_write_keeps_the_previous_ftp_copy_across_restart() {
    ftp_overwrite("journal-upload").await;
    ftp_overwrite("journal-delete").await;
}

#[tokio::test]
async fn a_larger_ftp_replacement_cannot_exceed_the_snapshot_limit() {
    ftp_overwrite("grew").await;
}

#[tokio::test]
async fn the_first_ftp_snapshot_obeys_the_bandwidth_limit_and_pause() {
    ftp_overwrite("pause-snapshot").await;
}

#[tokio::test]
async fn ftp_delete_leaves_a_file_that_changed_during_the_snapshot_alone() {
    ftp_overwrite("changed-snapshot-delete").await;
}

#[tokio::test]
async fn a_replacement_ftp_upload_can_pause_twice_and_still_undo() {
    ftp_overwrite("twice-stage").await;
    ftp_overwrite("twice-check").await;
}

#[tokio::test]
async fn an_interrupted_ftp_upload_keeps_the_original_baseline() {
    ftp_overwrite("interrupt-upload").await;
}

#[tokio::test]
async fn an_interrupted_ftp_addition_will_not_become_a_replacement() {
    ftp_overwrite("interrupt-add").await;
}

#[tokio::test]
async fn an_interrupted_ftp_download_keeps_the_original_baseline() {
    ftp_overwrite("interrupt-download").await;
}

#[tokio::test]
async fn a_resumed_ftp_download_never_installs_a_stale_prefix() {
    ftp_overwrite("resume-download").await;
    ftp_overwrite("resume-download-move").await;
    ftp_overwrite("resume-download-part").await;
}

async fn await_fixture(marker: &Path) {
    tokio::time::timeout(READY_TIMEOUT, async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("fixture did not reach {}", marker.display()));
}

async fn ftp_overwrite(case: &str) {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let python = manifest.join("../../spike/rig/ftpenv/bin/python");
    if !python.exists() {
        eprintln!("SKIP: FTP fixture needs the venv from ./spike/rig/setup.sh");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("server");
    fs::create_dir(&root).unwrap();
    let trace = dir.path().join("refusals");
    let mut server = tokio::process::Command::new(python)
        .arg(manifest.join("tests/ftp_overwrite_fixture.py"))
        .args([&root, &trace])
        .arg(case)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start loopback FTP fixture");
    let stdout = server.stdout.take().expect("fixture stdout");
    let mut port = String::new();
    let bytes = tokio::time::timeout(READY_TIMEOUT, BufReader::new(stdout).read_line(&mut port))
        .await
        .expect("FTP fixture startup timeout")
        .expect("read FTP fixture port");
    assert!(bytes > 0, "FTP fixture exited before announcing its port; check its stderr and the rig's pyftpdlib installation");
    let port: u16 = port.trim().parse().expect("fixture announced its port");
    let host = format!("ftp://owlery@127.0.0.1:{port}");

    let local = dir.path().join("replacement.bin");
    let remote = "/notes.bin";
    let landed = root.join("notes.bin");
    let original = b"original\x00bytes\xff";
    let replacement = b"replacement\x01";
    if !matches!(case, "appeared" | "interrupt-add") {
        fs::write(&landed, original).unwrap();
    }
    fs::write(&local, replacement).unwrap();

    let settings = matches!(case, "pause-delete" | "unretained" | "interrupt-unretained")
        .then_some(r#"{"keep_replaced_mb":0}"#);
    let settings = match case {
        _ if case.starts_with("resume-download") => {
            fs::write(&landed, vec![1; 1_048_576]).unwrap();
            Some(r#"{"speed_limits_on":true,"speed_limit_kb":512}"#)
        }
        "grew" => Some(r#"{"keep_replaced_mb":1}"#),
        "pause-snapshot" => {
            fs::write(&landed, vec![1; 2_000_000]).unwrap();
            Some(r#"{"speed_limits_on":true,"speed_limit_kb":128}"#)
        }
        _ => settings,
    };
    let mut daemon = Daemon::spawn_inner(Ssh::Env(Path::new("/dev/null")), settings);
    let proxy = client(&mut daemon).await;
    let conn = proxy.inner().connection();
    let history = HistoryProxy::new(conn).await.unwrap();
    let secrets = SecretsProxy::new(conn).await.unwrap();
    let mut prompts = secrets.receive_secret_needed().await.unwrap();
    let addition = matches!(case, "hidden" | "conflicting");
    let journal = daemon._scratch.path().join("state/owlery/journal.jsonl");
    if case.starts_with("journal-") {
        fs::create_dir_all(&journal).unwrap();
    }
    let id = if case == "pause-mkdir" {
        FilesProxy::new(conn)
            .await
            .unwrap()
            .make_dir("remote", &host, "/new-folder")
            .await
            .unwrap()
    } else if case.ends_with("-move") {
        proxy
            .enqueue_move(
                if case == "different-upload-move" {
                    "upload"
                } else {
                    "download"
                },
                &host,
                &local.to_string_lossy(),
                remote,
            )
            .await
            .unwrap()
    } else if case.ends_with("-delete") {
        FilesProxy::new(conn)
            .await
            .unwrap()
            .delete("remote", &host, remote)
            .await
            .unwrap()
    } else {
        let op = match case {
            "interrupt-download" | "resume-download" | "resume-download-part" => "download",
            _ if addition => "upload-new",
            _ => "upload",
        };
        proxy
            .enqueue(op, &host, &local.to_string_lossy(), remote)
            .await
            .unwrap()
    };
    let prompt = tokio::time::timeout(READY_TIMEOUT, prompts.next())
        .await
        .unwrap()
        .unwrap();
    secrets
        .provide_secret(*prompt.args().unwrap().id(), "owlery", false)
        .await
        .unwrap();

    if case.starts_with("resume-download") {
        let part = tokio::time::timeout(READY_TIMEOUT, async {
            loop {
                for entry in fs::read_dir(dir.path()).unwrap().flatten() {
                    let part = entry.path().join("file.filepart");
                    if fs::metadata(&part).is_ok_and(|m| m.len() > 0) {
                        return part;
                    }
                }
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .expect("download never wrote a partial");
        proxy.pause(id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(750)).await;
        assert!(fs::metadata(&part).unwrap().len() < 1_048_576);
        // Keep both fields used by a weak resume ledger. Change the middle
        // of the saved prefix, not the first or last byte of either file.
        let changed = if case.ends_with("-part") {
            &part
        } else {
            &landed
        };
        let modified = fs::metadata(changed).unwrap().modified().unwrap();
        let mut contents = fs::read(changed).unwrap();
        let index = fs::metadata(&part).unwrap().len() as usize / 2;
        contents[index] = 2;
        fs::write(changed, &contents).unwrap();
        fs::File::open(changed)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        proxy.resume(id).await.unwrap();
        let result = wait_until_terminal(&proxy, &daemon, id).await;
        finish_ftp_fixture(server).await;
        assert_eq!(result.state, "failed", "{case}: {result:?}");
        assert!(!result.will_retry, "{case}: {result:?}");
        assert_eq!(fs::read(&local).unwrap(), replacement);
        assert!(landed.is_file());
        assert_eq!(history.kept_bytes().await.unwrap(), 0);
        return;
    }
    if case == "grew" {
        let result = wait_until_terminal(&proxy, &daemon, id).await;
        finish_ftp_fixture(server).await;
        assert_eq!(result.state, "failed");
        assert!(!trace.exists(), "downloaded the larger replacement");
        assert_eq!(history.kept_bytes().await.unwrap(), 0);
        return;
    }
    if case == "pause-snapshot" {
        await_fixture(&trace).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        let pending = history.kept_bytes().await.unwrap();
        assert!(pending < 1_000_000, "ignored the 128 KiB/s cap: {pending}");
        proxy.pause(id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(history.kept_bytes().await.unwrap(), 0);
        assert_eq!(fs::read(&landed).unwrap(), vec![1; 2_000_000]);
        finish_ftp_fixture(server).await;
        return;
    }
    if case == "different-upload-move" {
        let result = wait_until_terminal(&proxy, &daemon, id).await;
        finish_ftp_fixture(server).await;
        assert_eq!(fs::read(&local).unwrap(), replacement);
        assert_eq!(fs::read(&landed).unwrap(), vec![b'?'; replacement.len()]);
        assert!(result.needs_review() && !result.will_retry, "{result:?}");
        return;
    }
    if case.starts_with("journal-") {
        let result = wait_until_terminal(&proxy, &daemon, id).await;
        assert!(
            result.needs_review() && !result.will_retry,
            "{case}: {result:?}"
        );
        assert!(proxy.retry(id).await.is_err());
        fs::remove_dir(journal).unwrap();
        daemon.restart_with_config(Path::new("/dev/null"));
        let restarted = client(&mut daemon).await;
        let history = HistoryProxy::new(restarted.inner().connection())
            .await
            .unwrap();
        let ops = history.recent_operations(10).await.unwrap();
        assert!(
            ops.iter().any(|op| op.path == remote && op.undoable),
            "{ops:?}"
        );
        assert_eq!(history.kept_bytes().await.unwrap(), original.len() as u64);
        assert!(restarted.retry(id).await.is_err());
        if case == "journal-delete" {
            assert!(!landed.exists());
        } else {
            assert_eq!(fs::read(&landed).unwrap(), replacement);
        }
        finish_ftp_fixture(server).await;
        return;
    }
    if case.starts_with("twice-") {
        for n in 1..=2 {
            let marker = dir.path().join(format!("pause-{n}"));
            await_fixture(&marker).await;
            proxy.pause(id).await.unwrap();
            // The progress callback sees the stop on the next reporter tick.
            tokio::time::sleep(Duration::from_millis(400)).await;
            fs::write(marker.with_extension("release"), []).unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(fs::read(&landed).unwrap(), original);
            proxy.resume(id).await.unwrap();
        }
        let job = wait_until_terminal(&proxy, &daemon, id).await;
        assert_eq!(job.state, "done", "{case}: {job:?}\n{}", daemon.log());
        assert_eq!(fs::read(&landed).unwrap(), replacement);
        let entry = history
            .recent_operations(10)
            .await
            .unwrap()
            .into_iter()
            .find(|o| o.path == remote && o.undoable)
            .expect("the previous version is still available");
        assert_eq!(history.kept_bytes().await.unwrap(), original.len() as u64);
        let restore = history.undo(entry.id).await.unwrap();
        let result = wait_until_terminal(&proxy, &daemon, restore).await;
        finish_ftp_fixture(server).await;
        assert_eq!(result.state, "done", "{case}: {result:?}");
        assert_eq!(fs::read(&landed).unwrap(), original);
        return;
    }

    if case.starts_with("interrupt-") {
        await_fixture(&trace).await;
        let edited = if case == "interrupt-download" {
            &local
        } else {
            &landed
        };
        let changed: &[u8] = if case == "interrupt-unretained" {
            let other = root.join("other");
            let same_size = b"external\x00bytes\xff";
            let time = fs::metadata(edited).unwrap().modified().unwrap();
            fs::write(&other, same_size).unwrap();
            fs::File::open(&other).unwrap().set_modified(time).unwrap();
            fs::rename(&other, edited).unwrap();
            same_size
        } else {
            fs::write(edited, b"another editor").unwrap();
            b"another editor"
        };
        daemon.restart_with_config(Path::new("/dev/null"));
        fs::write(trace.with_extension("release"), []).unwrap();
        let restarted = client(&mut daemon).await;
        let secrets = SecretsProxy::new(restarted.inner().connection())
            .await
            .unwrap();
        let job = tokio::time::timeout(READY_TIMEOUT, async {
            loop {
                for prompt in secrets.pending().await.unwrap() {
                    secrets
                        .provide_secret(prompt, "owlery", false)
                        .await
                        .unwrap();
                }
                let job = restarted
                    .list()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|j| j.id == id)
                    .unwrap();
                if matches!(job.state.as_str(), "failed" | "done") {
                    break job;
                }
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: {}", daemon.log()));
        finish_ftp_fixture(server).await;
        assert_eq!(fs::read(edited).unwrap(), changed, "{case}: {job:?}");
        assert_eq!(job.state, "failed", "{job:?}");
        assert!(!job.will_retry, "{job:?}");
        return;
    }

    if case.starts_with("changed-") {
        let result = wait_until_terminal(&proxy, &daemon, id).await;
        finish_ftp_fixture(server).await;
        assert_eq!(
            fs::read(&landed).ok().as_deref(),
            Some(&b"new owner"[..]),
            "{case}: {result:?}"
        );
        assert_eq!(result.state, "failed", "{case}: {result:?}");
        assert!(!result.will_retry);
        if case.ends_with("-move") {
            assert_eq!(fs::read(&local).unwrap(), original);
        }
        return;
    }

    if case.starts_with("pause-") || case.starts_with("restart-") {
        await_fixture(&trace).await;
    }

    if case.starts_with("restart-") {
        assert!(proxy.cancel_pending(id).await.is_err());
        daemon.restart_with_config(Path::new("/dev/null"));
        fs::write(trace.with_extension("release"), []).unwrap();
        let restarted = client(&mut daemon).await;
        let recovered = restarted
            .list()
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.id == id)
            .unwrap();
        assert_eq!(
            recovered.state, "failed",
            "must not replay after a crash: {recovered:?}"
        );
        assert!(!recovered.will_retry);
        assert!(restarted.retry(id).await.is_err());
        assert!(restarted.cancel_pending(id).await.is_err());
        assert!(restarted.list().await.unwrap().iter().any(|j| j.id == id));
        let history = HistoryProxy::new(restarted.inner().connection())
            .await
            .unwrap();
        let retained = history.recent_operations(10).await.unwrap();
        if case.ends_with("-move") {
            assert_eq!(fs::read(&local).unwrap(), original);
            let local_entry = retained
                .iter()
                .find(|o| o.path == local.to_string_lossy() && o.undoable)
                .unwrap();
            assert!(
                history.undo(local_entry.id).await.is_err(),
                "recovery would overwrite the only copy"
            );
            fs::rename(&local, dir.path().join("saved")).unwrap();
            assert_eq!(history.undo(local_entry.id).await.unwrap(), 0);
            assert_eq!(fs::read(&local).unwrap(), replacement);
        } else {
            assert!(retained.iter().any(|o| o.path == remote && o.undoable));
            assert_eq!(history.kept_bytes().await.unwrap(), original.len() as u64);
        }
        let expected: &[u8] = if case == "restart-verifying-move" {
            original
        } else {
            b"new owner"
        };
        assert_eq!(fs::read(&landed).unwrap(), expected);
        if case == "restart-verifying-move" {
            let temporary = daemon._scratch.path().join("temporary");
            assert!(
                fs::read_dir(temporary).unwrap().next().is_none(),
                "a crash during verification must not leave a copy of the server data in TMPDIR"
            );
        }
        finish_ftp_fixture(server).await;
        return;
    }

    if case.starts_with("lost-") {
        let failed = wait_until_terminal(&proxy, &daemon, id).await;
        assert_eq!(failed.state, "failed");
        if case == "lost-move" {
            assert!(
                !failed.detail.contains("original is still there"),
                "cannot know whether removal succeeded"
            );
            assert!(failed.needs_review() && !failed.will_retry);
            assert!(proxy.retry(id).await.is_err());
            assert_eq!(fs::read(&local).unwrap(), original);
            assert_eq!(fs::read(&landed).unwrap(), b"new owner");
            finish_ftp_fixture(server).await;
            return;
        }
        assert!(
            !failed.will_retry,
            "the server applied the request, never replay it: {failed:?}"
        );
        assert!(
            proxy.retry(id).await.is_err(),
            "require fresh review of the path"
        );
        let ops = history.recent_operations(10).await.unwrap();
        let op = ops
            .iter()
            .find(|o| o.path == remote && o.undoable)
            .expect("the previous version must remain recoverable");
        assert_eq!(op.state, "failed");
        let expected: &[u8] = if case == "lost-delete" {
            b"new owner"
        } else {
            replacement
        };
        assert_eq!(fs::read(&landed).unwrap(), expected);
        // Recovery must not itself overwrite an unreviewed file.
        let blocked = history.undo(op.id).await.unwrap();
        assert_eq!(
            wait_until_terminal(&proxy, &daemon, blocked).await.state,
            "failed"
        );
        assert_eq!(fs::read(&landed).unwrap(), expected);
        fs::rename(&landed, root.join("moved-aside.bin")).unwrap();
        let restored = history.undo(op.id).await.unwrap();
        assert_eq!(
            wait_until_terminal(&proxy, &daemon, restored).await.state,
            "done"
        );
        assert_eq!(fs::read(&landed).unwrap(), original);
        finish_ftp_fixture(server).await;
        return;
    }

    if case.starts_with("pause-") {
        proxy.pause(id).await.unwrap();
        if case != "pause-delete" {
            // Let the progress reporter see Pause during the final check.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        fs::write(trace.with_extension("release"), []).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(fs::read(&landed).expect("a paused job ran"), original);
        assert!(
            !root.join("new-folder").exists(),
            "created the folder after Pause"
        );
        assert_eq!(
            proxy
                .list()
                .await
                .unwrap()
                .iter()
                .find(|j| j.id == id)
                .unwrap()
                .state,
            "paused"
        );
        if case == "pause-cleanup" {
            let stage = fs::read_dir(&root)
                .unwrap()
                .flatten()
                .find(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".owlery-upload-")
                })
                .unwrap()
                .path();
            let part = stage.with_file_name(format!(
                "{}.filepart",
                stage.file_name().unwrap().to_str().unwrap()
            ));
            fs::write(&part, b"private part").unwrap();
            let unrelated = root.join("notes.bin.filepart");
            fs::write(&unrelated, b"other program").unwrap();
            proxy.cancel(id).await.unwrap();
            let next = proxy
                .enqueue(
                    "download",
                    &host,
                    &dir.path().join("proof").to_string_lossy(),
                    remote,
                )
                .await
                .unwrap();
            assert_eq!(
                wait_until_terminal(&proxy, &daemon, next).await.state,
                "done"
            );
            assert!(
                !stage.exists() && !part.exists(),
                "a cancelled upload leaked its private data"
            );
            assert_eq!(fs::read(unrelated).unwrap(), b"other program");
        }
        finish_ftp_fixture(server).await;
        return;
    }

    let changed = matches!(case, "edited" | "appeared" | "unretained");
    if addition || case == "unreadable" || changed {
        let job = wait_until_terminal(&proxy, &daemon, id).await;
        finish_ftp_fixture(server).await;
        assert_eq!(
            job.state, "failed",
            "overwrote an unchecked destination: {job:?}"
        );
        assert!(!trace.exists(), "tried to rename over an existing file");
        let expected = if changed {
            b"external\x00bytes\xff"
        } else {
            original
        };
        assert_eq!(fs::read(&landed).unwrap(), expected);
        return;
    }

    // Queue completion and journal publication are separate. Wait for the
    // successful retry's journal entry, then check both interfaces.
    let ops = tokio::time::timeout(JOB_TIMEOUT, async {
        loop {
            let ops = history.recent_operations(10).await.unwrap();
            if ops.iter().any(|o| o.path == remote && o.state == "done") {
                break ops;
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("retry never completed: {}", daemon.log()));

    assert_eq!(wait_until_terminal(&proxy, &daemon, id).await.state, "done");
    if case == "crash-comparison" {
        let op = ops.iter().find(|o| o.path == remote && o.undoable).unwrap();
        let marker = trace.with_extension("checking");
        tokio::select! {
            result = history.diff_version(op.id) => panic!("expected a comparison in progress: {result:?}"),
            () = await_fixture(&marker) => {}
        }
        daemon.restart_with_config(Path::new("/dev/null"));
        fs::write(trace.with_extension("release"), []).unwrap();
        let _restarted = client(&mut daemon).await;
        finish_ftp_fixture(server).await;
        let temporary = daemon._scratch.path().join("temporary");
        assert!(
            fs::read_dir(temporary).unwrap().next().is_none(),
            "comparison leaked temporary data"
        );
        return;
    }
    let retry = if case == "remove" {
        "absent"
    } else {
        "present"
    };
    assert_eq!(
        fs::read_to_string(&trace).unwrap(),
        format!("present\n{retry}\n")
    );
    assert_eq!(fs::read(&landed).unwrap(), replacement);
    let uploads: Vec<_> = ops
        .iter()
        .filter(|o| o.path == remote && o.direction == "upload")
        .collect();
    assert_eq!(uploads.len(), 2, "one failure and one successful retry");
    let failed = uploads
        .iter()
        .find(|o| o.state == "failed")
        .expect("failed attempt in history");
    assert!(!failed.undoable);
    let done = uploads
        .iter()
        .find(|o| o.state == "done")
        .expect("retry in history");
    assert!(
        done.id > failed.id && done.undoable,
        "retry should own the original version"
    );
    let restored = history.undo(done.id).await.expect("undo FTP overwrite");
    let job = wait_until_terminal(&proxy, &daemon, restored).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());
    assert_eq!(fs::read(&landed).unwrap(), original);

    finish_ftp_fixture(server).await;
}

async fn finish_ftp_fixture(mut server: tokio::process::Child) {
    drop(server.stdin.take());
    let status = tokio::time::timeout(READY_TIMEOUT, server.wait())
        .await
        .expect("FTP fixture shutdown timeout")
        .expect("reap FTP fixture");
    assert!(status.success(), "FTP fixture exited with {status}");
}

#[tokio::test]
async fn an_overwrite_keeps_the_old_version_and_can_be_undone() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let history = HistoryProxy::new(proxy.inner().connection())
        .await
        .expect("history proxy");

    // Something already on the "server", with bytes worth not losing.
    let uploads = format!("{}/uploads", rig.sandbox);
    fs::create_dir_all(&uploads).unwrap();
    let remote = format!("{uploads}/notes.txt");
    fs::write(&remote, b"THE ORIGINAL, WHICH MUST SURVIVE\n").unwrap();

    // ...and something different about to replace it.
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("notes.txt");
    fs::write(&local, b"THE REPLACEMENT\n").unwrap();

    let id = proxy
        .enqueue("upload", "spike-direct", &local.to_string_lossy(), &remote)
        .await
        .expect("enqueue the overwrite");
    let job = wait_until_terminal(&proxy, &daemon, id).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());
    assert_eq!(
        fs::read(&remote).unwrap(),
        b"THE REPLACEMENT\n",
        "the overwrite should have happened"
    );

    // The journal should know it happened, and that it replaced something.
    let recent = history.recent_operations(10).await.expect("recent");
    let op = recent
        .iter()
        .find(|o| o.path == remote && o.direction == "upload")
        .expect("the overwrite is in the history");
    assert_eq!(op.state, "done");
    assert!(
        op.undoable,
        "it replaced a file, so the old version should have been kept"
    );
    assert!(
        history.kept_bytes().await.unwrap_or(0) > 0,
        "the kept version should be on disk"
    );

    // Undo. An upload is undone by queueing an upload of the kept version, so
    // it comes back as a job id rather than finishing inline.
    let restore_job = history.undo(op.id).await.expect("undo");
    assert_ne!(restore_job, 0, "undoing an upload should queue a transfer");
    let job = wait_until_terminal(&proxy, &daemon, restore_job).await;
    assert_eq!(
        job.state,
        "done",
        "the restore should complete: {} — log:\n{}",
        job.detail,
        daemon.log()
    );

    assert_eq!(
        fs::read(&remote).unwrap(),
        b"THE ORIGINAL, WHICH MUST SURVIVE\n",
        "undo should have put the original bytes back"
    );

    // And the undo is itself an operation that replaced something, so it can be
    // undone in turn — redo, without a line of code that knows the word.
    let recent = history.recent_operations(10).await.expect("recent");
    let restore = recent
        .iter()
        .find(|o| o.id > op.id && o.path == remote)
        .expect("the restore is in the history too");
    assert!(restore.undoable, "undoing an undo should be possible");

    fs::remove_file(&remote).ok();
}

#[tokio::test]
async fn a_transfer_that_replaced_nothing_offers_no_undo() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let history = HistoryProxy::new(proxy.inner().connection())
        .await
        .expect("history proxy");

    // Undo puts back what was there. Landing somewhere empty replaced nothing,
    // and offering an undo would mean deleting a file the user never asked to
    // lose.
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("index.html");
    let id = proxy
        .enqueue(
            "download",
            "spike-direct",
            &local.to_string_lossy(),
            &format!("{}/index.html", rig.sandbox),
        )
        .await
        .expect("enqueue");
    let job = wait_until_terminal(&proxy, &daemon, id).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());

    let recent = history.recent_operations(10).await.expect("recent");
    let op = recent
        .iter()
        .find(|o| o.path == local.to_string_lossy())
        .expect("in the history");
    assert!(!op.undoable, "nothing was replaced");
    assert!(
        history.undo(op.id).await.is_err(),
        "and asking to undo it should be refused, not silently do nothing"
    );
}

// ---------------------------------------------------------------------------
// Deleting, renaming and making folders
//
// The operations with no `.filepart` staging behind them: by the time one has
// gone wrong it has already happened. These run against the real server, and
// what they are really checking is the promise — that a delete keeps a copy
// first, and that the copy comes back.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_remote_delete_keeps_a_copy_and_the_copy_comes_back() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let conn = proxy.inner().connection();
    let files = FilesProxy::new(conn).await.expect("files proxy");
    let history = HistoryProxy::new(conn).await.expect("history proxy");

    // The whole feature in one test. User research puts "it never eats
    // their work" at the top of why people stay with clients they dislike, and
    // a deleted file is the thing people actually panic about — so the promise
    // is not "we asked first", it is "you can get it back".
    let remote = format!(
        "{}/uploads/delete-me-{}.txt",
        rig.sandbox,
        std::process::id()
    );
    fs::write(&remote, b"THE ONLY COPY\n").expect("stage a file to delete");

    let job = files
        .delete("remote", "spike-direct", &remote)
        .await
        .expect("delete accepted");
    assert_ne!(job, 0, "a remote delete is queued, not done inline");
    let job = wait_until_terminal(&proxy, &daemon, job).await;
    assert_eq!(
        job.state,
        "done",
        "the delete should complete: {} — log:\n{}",
        job.detail,
        daemon.log()
    );
    assert!(
        !Path::new(&remote).exists(),
        "and the file should actually be gone"
    );

    let recent = history.recent_operations(10).await.expect("recent");
    let op = recent
        .iter()
        .find(|o| o.path == remote && o.kind == "delete")
        .expect("the delete is in the history");
    assert_eq!(op.state, "done");
    assert_eq!(op.direction, "", "nothing moved, so there is no direction");
    assert!(
        op.undoable,
        "a copy should have been kept — log:\n{}",
        daemon.log()
    );

    // Put it back. An upload of the kept version, so it comes back as a job.
    let restore = history.undo(op.id).await.expect("undo the delete");
    assert_ne!(restore, 0, "restoring to the server is queued");
    let job = wait_until_terminal(&proxy, &daemon, restore).await;
    assert_eq!(
        job.state,
        "done",
        "the restore should complete: {} — log:\n{}",
        job.detail,
        daemon.log()
    );
    assert_eq!(
        fs::read(&remote).unwrap(),
        b"THE ONLY COPY\n",
        "the bytes that were deleted are the bytes that came back"
    );

    fs::remove_file(&remote).ok();
}

#[tokio::test]
async fn a_paused_delete_stays_paused_and_deletes_nothing() {
    // Pausing a delete while its copy was being fetched used to count as a
    // failure: `Paused` became `Failed`, and the automatic retry two seconds
    // later deleted the file the user had just stopped (2026-12-09). Throttled
    // so the copy is still coming when the pause lands.
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn_with_settings(
        &rig,
        r#"{"theme":"system","save_passwords":true,"speed_limits_on":true,"speed_limit_kb":64}"#,
    );
    let proxy = client(&mut daemon).await;
    let files = FilesProxy::new(proxy.inner().connection())
        .await
        .expect("files proxy");
    let remote = format!(
        "{}/uploads/paused-delete-{}.bin",
        rig.sandbox,
        std::process::id()
    );
    fs::write(&remote, vec![b'k'; 2_000_000]).expect("stage a file to delete");

    let id = files
        .delete("remote", "spike-direct", &remote)
        .await
        .expect("delete accepted");
    let deadline = Instant::now() + JOB_TIMEOUT;
    loop {
        let job = proxy.list().await.unwrap().into_iter().find(|j| j.id == id);
        if job.is_some_and(|j| j.state == "running" && j.bytes_done > 0) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the delete never started copying"
        );
        tokio::time::sleep(POLL).await;
    }
    proxy.pause(id).await.expect("pause");

    // Longer than the engine's first retry backoff.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let job = proxy
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .expect("still listed");
    assert_eq!(
        job.state,
        "paused",
        "a pause is not a failure: {} — log:\n{}",
        job.detail,
        daemon.log()
    );
    assert!(Path::new(&remote).exists(), "and nothing was deleted");

    proxy.cancel(id).await.expect("cancel");
    fs::remove_file(&remote).ok();
}

/// A file this user may replace or delete but not read: mode 000 in a folder
/// they own. Returns `None` when running as root, where nothing is unreadable.
fn unreadable(path: &Path, contents: &[u8]) -> Option<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    fs::File::open(path).is_err().then_some(())
}

fn readable_again(path: &Path) -> Vec<u8> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::read(path).unwrap()
}

// Invariants 7 and 10. A copy that could not be made used to read as "nothing
// was there", so these three went ahead and the file was gone with no kept
// version and no warning, while the confirmation had promised it could be
// undone.

#[tokio::test]
async fn a_local_delete_that_cannot_keep_a_copy_deletes_nothing() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let files = FilesProxy::new(proxy.inner().connection()).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("sealed.txt");
    if unreadable(&local, b"STILL HERE\n").is_none() {
        return;
    }
    let refused = files
        .delete("local", "spike-direct", &local.to_string_lossy())
        .await;
    assert!(refused.is_err(), "the delete must be refused: {refused:?}");
    assert_eq!(readable_again(&local), b"STILL HERE\n");
}

#[tokio::test]
async fn a_remote_delete_that_cannot_keep_a_copy_deletes_nothing() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let files = FilesProxy::new(proxy.inner().connection()).await.unwrap();

    let remote = format!("{}/uploads/sealed-{}.txt", rig.sandbox, std::process::id());
    if unreadable(Path::new(&remote), b"STILL HERE\n").is_none() {
        return;
    }
    let job = files
        .delete("remote", "spike-direct", &remote)
        .await
        .expect("a remote delete is queued");
    let job = wait_until_terminal(&proxy, &daemon, job).await;
    assert_eq!(job.state, "failed", "it must not be done: {}", job.detail);
    assert!(
        job.detail.contains("Could not keep a copy"),
        "{}",
        job.detail
    );
    proxy.cancel(job.id).await.ok();
    assert_eq!(readable_again(Path::new(&remote)), b"STILL HERE\n");
    fs::remove_file(&remote).ok();
}

#[tokio::test]
async fn an_upload_that_cannot_keep_the_old_copy_replaces_nothing() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("new.txt");
    fs::write(&local, b"NEW\n").unwrap();
    let remote = format!(
        "{}/uploads/sealed-up-{}.txt",
        rig.sandbox,
        std::process::id()
    );
    if unreadable(Path::new(&remote), b"OLD, AND WANTED\n").is_none() {
        return;
    }
    let id = proxy
        .enqueue("upload", "spike-direct", &local.to_string_lossy(), &remote)
        .await
        .expect("enqueue");
    let job = wait_until_terminal(&proxy, &daemon, id).await;
    assert_eq!(job.state, "failed", "it must not be done: {}", job.detail);
    assert!(
        job.detail.contains("Could not keep a copy"),
        "{}",
        job.detail
    );
    proxy.cancel(id).await.ok();
    assert_eq!(readable_again(Path::new(&remote)), b"OLD, AND WANTED\n");
    fs::remove_file(&remote).ok();
}

#[tokio::test]
async fn a_local_delete_finishes_inline_and_is_still_undoable() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let conn = proxy.inner().connection();
    let files = FilesProxy::new(conn).await.expect("files proxy");
    let history = HistoryProxy::new(conn).await.expect("history proxy");

    // Local work needs no session, so queueing it would buy nothing but a row
    // that is stale before it is drawn. It still has to be *recorded* — the
    // safety promise must not depend on which pane the file was in.
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("notes.txt");
    fs::write(&local, b"LOCAL, AND WANTED\n").unwrap();
    let path = local.to_string_lossy().into_owned();

    let job = files
        .delete("local", "spike-direct", &path)
        .await
        .expect("delete accepted");
    assert_eq!(job, 0, "a local delete is done by the time it answers");
    assert!(!local.exists(), "and it is done, not merely accepted");

    let recent = history.recent_operations(10).await.expect("recent");
    let op = recent
        .iter()
        .find(|o| o.path == path)
        .expect("the delete is in the history");
    assert_eq!(op.kind, "delete");
    assert!(op.undoable, "a copy was kept");

    assert_eq!(
        history.undo(op.id).await.expect("undo"),
        0,
        "and putting a local file back is inline too"
    );
    assert_eq!(
        fs::read(&local).unwrap(),
        b"LOCAL, AND WANTED\n",
        "the file is back, byte for byte"
    );
}

#[tokio::test]
async fn a_rename_refuses_a_name_that_is_taken_and_is_undone_by_renaming_back() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let conn = proxy.inner().connection();
    let files = FilesProxy::new(conn).await.expect("files proxy");
    let history = HistoryProxy::new(conn).await.expect("history proxy");

    let pid = std::process::id();
    let from = format!("{}/uploads/before-{pid}.txt", rig.sandbox);
    let onto = format!("{}/uploads/taken-{pid}.txt", rig.sandbox);
    let to = format!("{}/uploads/after-{pid}.txt", rig.sandbox);
    fs::write(&from, b"the file\n").unwrap();
    fs::write(&onto, b"something else entirely\n").unwrap();

    // Renaming onto an existing file must not replace it. SFTP's rename does,
    // atomically where `posix-rename` is offered, so this is the one place the
    // refusal has to be checked against a real server.
    let job = files
        .rename("remote", "spike-direct", &from, &onto)
        .await
        .expect("accepted onto the queue");
    let job = wait_until_terminal(&proxy, &daemon, job).await;
    assert_eq!(job.state, "failed", "renaming onto a taken name must fail");
    assert!(
        job.detail.contains("already exists"),
        "and say why: {}",
        job.detail
    );
    assert_eq!(
        fs::read(&onto).unwrap(),
        b"something else entirely\n",
        "the file in the way is untouched"
    );

    // The ordinary case, and its undo.
    let job = files
        .rename("remote", "spike-direct", &from, &to)
        .await
        .expect("accepted");
    let job = wait_until_terminal(&proxy, &daemon, job).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());
    assert!(Path::new(&to).exists() && !Path::new(&from).exists());

    let recent = history.recent_operations(10).await.expect("recent");
    let op = recent
        .iter()
        .find(|o| o.path == to && o.kind == "rename")
        .expect("the rename is in the history");
    assert_eq!(op.from, from, "the record carries the name it had");
    assert!(
        op.undoable,
        "and a rename needs nothing kept to be reversible"
    );

    let back = history.undo(op.id).await.expect("undo the rename");
    let job = wait_until_terminal(&proxy, &daemon, back).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());
    assert!(
        Path::new(&from).exists() && !Path::new(&to).exists(),
        "renaming back put the old name back"
    );

    for p in [&from, &onto, &to] {
        fs::remove_file(p).ok();
    }
}

#[tokio::test]
async fn a_folder_is_made_removed_and_refuses_to_go_with_something_in_it() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let conn = proxy.inner().connection();
    let files = FilesProxy::new(conn).await.expect("files proxy");

    let dir = format!("{}/uploads/made-{}", rig.sandbox, std::process::id());
    let job = files
        .make_dir("remote", "spike-direct", &dir)
        .await
        .expect("accepted");
    let job = wait_until_terminal(&proxy, &daemon, job).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());
    assert!(Path::new(&dir).is_dir());

    // The refusal that makes "delete the contents first, deepest first" a
    // checkable plan rather than a hope. Without it a mis-ordered plan would
    // take the contents with it and report success.
    let inside = format!("{dir}/still-here.txt");
    fs::write(&inside, b"not empty\n").unwrap();
    let job = files
        .remove_dir("remote", "spike-direct", &dir)
        .await
        .expect("accepted");
    let job = wait_until_terminal(&proxy, &daemon, job).await;
    assert_eq!(
        job.state, "failed",
        "a directory with a file in it must stay"
    );
    assert!(Path::new(&inside).exists(), "and so must the file");

    fs::remove_file(&inside).unwrap();
    let job = files
        .remove_dir("remote", "spike-direct", &dir)
        .await
        .expect("accepted");
    let job = wait_until_terminal(&proxy, &daemon, job).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());
    assert!(!Path::new(&dir).exists());
}

#[tokio::test]
async fn a_delete_too_large_to_keep_says_so_rather_than_pretending() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    // The daemon reads the ceiling from the user's settings at the moment of
    // the delete, so this is the path a person who turned keeping off actually
    // takes rather than a mock of it.
    let mut daemon = Daemon::spawn_keeping(&rig, 0);
    let proxy = client(&mut daemon).await;
    let conn = proxy.inner().connection();
    let files = FilesProxy::new(conn).await.expect("files proxy");
    let history = HistoryProxy::new(conn).await.expect("history proxy");
    let remote = format!("{}/uploads/too-big-{}.bin", rig.sandbox, std::process::id());
    fs::write(&remote, vec![b'x'; 8192]).unwrap();

    let job = files
        .delete("remote", "spike-direct", &remote)
        .await
        .expect("accepted");
    let job = wait_until_terminal(&proxy, &daemon, job).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());
    assert!(!Path::new(&remote).exists(), "it is still deleted");

    let recent = history.recent_operations(10).await.expect("recent");
    let op = recent
        .iter()
        .find(|o| o.path == remote)
        .expect("it is in the history either way");
    assert_eq!(op.kind, "delete");
    assert!(
        !op.undoable,
        "nothing was kept, so the history must not offer to put it back"
    );
    assert!(
        history.undo(op.id).await.is_err(),
        "and asking anyway is refused rather than silently doing nothing"
    );
}

// ---------------------------------------------------------------------------
// Moving
//
// A move is a transfer whose source does not survive it, and the whole risk is
// in the order: remove too early and the file is gone before it arrived. So
// these check both ends — that the bytes are at the destination *and* that the
// original is not there any more.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_move_up_leaves_nothing_behind_and_can_be_moved_back() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let history = HistoryProxy::new(proxy.inner().connection())
        .await
        .expect("history proxy");

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("moving.txt");
    fs::write(&local, b"MOVED, NOT COPIED\n").unwrap();
    let remote = format!("{}/uploads/moved-{}.txt", rig.sandbox, std::process::id());

    let id = proxy
        .enqueue_move("upload", "spike-direct", &local.to_string_lossy(), &remote)
        .await
        .expect("enqueue move");
    let job = wait_until_terminal(&proxy, &daemon, id).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());

    assert_eq!(
        fs::read(&remote).unwrap(),
        b"MOVED, NOT COPIED\n",
        "the bytes arrived"
    );
    assert!(
        !local.exists(),
        "and the original is gone — otherwise this was a copy"
    );

    // One line in the history, not a transfer and a delete.
    let recent = history.recent_operations(10).await.expect("recent");
    let moves: Vec<_> = recent.iter().filter(|o| o.kind == "move").collect();
    assert_eq!(moves.len(), 1, "a move is one operation: {recent:?}");
    let op = moves[0];
    assert_eq!(op.path, remote, "where it ended up");
    assert_eq!(op.from, local.to_string_lossy(), "and where it was");
    assert!(op.undoable, "a move needs nothing kept to be reversible");

    // Undo is a move the other way — same job, opposite direction.
    let back = history.undo(op.id).await.expect("undo the move");
    assert_ne!(back, 0, "moving back to this machine is queued");
    let job = wait_until_terminal(&proxy, &daemon, back).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());

    assert_eq!(
        fs::read(&local).unwrap(),
        b"MOVED, NOT COPIED\n",
        "it came back, byte for byte"
    );
    assert!(
        !Path::new(&remote).exists(),
        "and it is no longer on the server — an undone move is not a copy either"
    );
}

#[tokio::test]
async fn a_move_down_removes_the_file_from_the_server() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    // The other direction, because the source lives on the other machine and
    // is removed through a different call — one that talks to the server.
    let remote = format!("{}/uploads/coming-{}.txt", rig.sandbox, std::process::id());
    fs::write(&remote, b"OFF THE SERVER\n").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("arrived.txt");

    let id = proxy
        .enqueue_move(
            "download",
            "spike-direct",
            &local.to_string_lossy(),
            &remote,
        )
        .await
        .expect("enqueue move");
    let job = wait_until_terminal(&proxy, &daemon, id).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());

    assert_eq!(fs::read(&local).unwrap(), b"OFF THE SERVER\n");
    assert!(
        !Path::new(&remote).exists(),
        "the server's copy is gone, which is what made it a move"
    );
}

#[tokio::test]
async fn a_move_that_cannot_remove_the_source_says_so_and_keeps_both() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    // The half-done case, which is the one worth being explicit about: the
    // bytes are committed at the destination and the original could not be
    // removed. Nothing is lost — the file is simply in both places — and the
    // job says exactly that rather than reporting a success that would leave
    // the user believing there is one copy.
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("stubborn.txt");
    fs::write(&local, b"cannot be removed\n").unwrap();
    let remote = format!(
        "{}/uploads/stubborn-{}.txt",
        rig.sandbox,
        std::process::id()
    );

    // Make the *directory* read-only, so the file transfers but the unlink
    // fails — removing a file needs write permission on its directory.
    let mut perms = fs::metadata(dir.path()).unwrap().permissions();
    let original = perms.clone();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o500);
    fs::set_permissions(dir.path(), perms).unwrap();

    let id = proxy
        .enqueue_move("upload", "spike-direct", &local.to_string_lossy(), &remote)
        .await
        .expect("enqueue move");
    let job = wait_until_terminal(&proxy, &daemon, id).await;

    // Put the permissions back before asserting, or a failure here leaves a
    // directory the test harness cannot clean up.
    fs::set_permissions(dir.path(), original).unwrap();

    assert_eq!(job.state, "failed", "a half-done move is not a success");
    assert!(
        job.detail.contains("the original is still there"),
        "and it says which half did not happen: {}",
        job.detail
    );
    assert_eq!(
        fs::read(&remote).unwrap(),
        b"cannot be removed\n",
        "the bytes did arrive — nothing was lost"
    );
    assert!(local.exists(), "and the original is still where it was");

    fs::remove_file(&remote).ok();
}

#[tokio::test]
async fn a_queued_directory_removal_waits_for_the_jobs_ahead_of_it() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;

    // This is the whole reason a *local* directory removal can be queued at
    // all. Run inline, as `Files1` would, it fires while the transfers are
    // still going and refuses on a directory that is not empty yet.
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("tree");
    fs::create_dir(&sub).unwrap();
    let local = sub.join("inside.txt");
    fs::write(&local, b"in a folder\n").unwrap();
    let remote = format!("{}/uploads/tree-{}.txt", rig.sandbox, std::process::id());

    let move_id = proxy
        .enqueue_move("upload", "spike-direct", &local.to_string_lossy(), &remote)
        .await
        .expect("enqueue move");
    let rmdir_id = proxy
        .enqueue_remove_dir("local", "spike-direct", &sub.to_string_lossy())
        .await
        .expect("enqueue the removal");
    assert!(
        rmdir_id > move_id,
        "queued behind the move, which is what makes the order hold"
    );

    let job = wait_until_terminal(&proxy, &daemon, move_id).await;
    assert_eq!(job.state, "done", "{} — log:\n{}", job.detail, daemon.log());
    let job = wait_until_terminal(&proxy, &daemon, rmdir_id).await;
    assert_eq!(
        job.state,
        "done",
        "the folder was empty by the time its turn came: {} — log:\n{}",
        job.detail,
        daemon.log()
    );
    assert!(!sub.exists(), "and it is gone");

    fs::remove_file(&remote).ok();
}

// ---- running more than one at a time --------------------------------------

/// Three uploads, slowed by a cap so they are on the wire long enough to be
/// seen together, watched until every one is finished. Returns the most that
/// were `running` in any single listing.
///
/// A cap rather than the chaos proxy: the proxy throttles one connection, and
/// what this needs is three connections that each take seconds. The cap is
/// per host and shared, so three at once take about as long as three in a
/// row — which is fine, because the question is *overlap*, not speed.
async fn upload_three_and_count_overlap(settings: &str) -> usize {
    const EACH: usize = 1_200_000;
    const ALL_DONE: Duration = Duration::from_secs(90);
    let rig = rig().expect("checked by the caller");
    let mut daemon = Daemon::spawn_with_settings(&rig, settings);
    let proxy = client(&mut daemon).await;
    let dir = tempfile::tempdir().unwrap();
    let mut ids = Vec::new();
    let mut remotes = Vec::new();
    for n in 0..3u8 {
        let local = dir.path().join(format!("payload-{n}.bin"));
        fs::write(&local, vec![b'a' + n; EACH]).unwrap();
        let remote = format!(
            "{}/uploads/e2e-parallel-{}-{n}.bin",
            rig.sandbox,
            std::process::id()
        );
        let id = proxy
            .enqueue("upload", "spike-direct", &local.to_string_lossy(), &remote)
            .await
            .expect("enqueue upload");
        ids.push(id);
        remotes.push(remote);
    }

    let deadline = Instant::now() + ALL_DONE;
    let mut most_at_once = 0;
    let mut finished = false;
    while Instant::now() < deadline {
        let jobs = proxy.list().await.expect("list jobs");
        let ours: Vec<&JobView> = jobs.iter().filter(|j| ids.contains(&j.id)).collect();
        assert_eq!(ours.len(), 3, "a job vanished while unfinished");
        let running = ours.iter().filter(|j| j.state == "running").count();
        most_at_once = most_at_once.max(running);
        if let Some(bad) = ours.iter().find(|j| j.state == "failed") {
            panic!(
                "job {} failed: {} — daemon log:\n{}",
                bad.id,
                bad.detail,
                daemon.log()
            );
        }
        if ours.iter().all(|j| j.state == "done") {
            finished = true;
            break;
        }
        tokio::time::sleep(POLL).await;
    }
    let sizes: Vec<Option<u64>> = remotes
        .iter()
        .map(|r| fs::metadata(r).ok().map(|m| m.len()))
        .collect();
    for r in &remotes {
        fs::remove_file(r).ok();
    }
    assert!(
        finished,
        "the three uploads did not all finish within {ALL_DONE:?} — daemon log:\n{}",
        daemon.log()
    );
    for (r, size) in remotes.iter().zip(sizes) {
        assert_eq!(size, Some(EACH as u64), "{r} is not the whole file");
        assert!(
            !Path::new(&format!("{r}.filepart")).exists(),
            "a done job must not leave a .filepart beside the file"
        );
    }
    most_at_once
}

#[tokio::test]
async fn three_uploads_run_side_by_side_when_the_settings_say_so() {
    if rig().is_none() {
        return;
    }
    let _bus = BUS.lock().await;
    let most = upload_three_and_count_overlap(
        r#"{"transfers_at_once":3,"speed_limits_on":true,"speed_limit_kb":400}"#,
    )
    .await;
    assert!(
        most >= 2,
        "asked for three at once and never saw more than {most} running together"
    );
}

#[tokio::test]
async fn by_default_one_transfer_runs_at_a_time() {
    // The proof that an existing install is unchanged: with nothing in the
    // file about it, the engine is the serial engine it always was.
    if rig().is_none() {
        return;
    }
    let _bus = BUS.lock().await;
    let most =
        upload_three_and_count_overlap(r#"{"speed_limits_on":true,"speed_limit_kb":400}"#).await;
    assert_eq!(
        most, 1,
        "nothing asked for parallel transfers and {most} were running together"
    );
}

// ---------------------------------------------------------------------------
// Editing in place
// ---------------------------------------------------------------------------

/// A failed recovery download exhausts five attempts with 2+4+8+16 seconds
/// of backoff. Allow that budget plus connection time and the final edit poll.
const EDIT_TIMEOUT: Duration = Duration::from_secs(45);

/// Poll `List` until session `id` satisfies `settled`.
///
/// A predicate rather than a state name, because "ready" is where a session
/// *starts*: a helper waiting for a state would return the instant it was
/// called and report the answer to a question the test had not asked yet. What
/// the tests are really waiting for is a count going up, or one of two
/// outcomes — deliberately one of two, because a helper that waited only for
/// the outcome the test hoped for would turn a wrong answer into a timeout with
/// nothing in it.
async fn wait_for_edit(
    edit: &EditProxy<'_>,
    daemon: &Daemon,
    id: u64,
    wanted: &str,
    settled: impl Fn(&owlery_daemon::service::EditView) -> bool,
) -> owlery_daemon::service::EditView {
    let deadline = Instant::now() + EDIT_TIMEOUT;
    let mut last = String::from("<never listed>");
    while Instant::now() < deadline {
        let sessions = edit.list().await.expect("list edits");
        match sessions.into_iter().find(|s| s.id == id) {
            Some(s) if settled(&s) => return s,
            Some(s) => last = format!("{} ({}), {} saves", s.state, s.note, s.saves),
            None => panic!("edit session {id} vanished"),
        }
        tokio::time::sleep(POLL).await;
    }
    panic!(
        "edit session {id} was still \"{last}\" after {EDIT_TIMEOUT:?}, waiting for {wanted} \
         — daemon log:\n{}",
        daemon.log()
    );
}

/// The session has finished whatever it was doing.
fn at_rest(s: &owlery_daemon::service::EditView) -> bool {
    matches!(s.state.as_str(), "ready" | "stale" | "failed")
}

#[tokio::test]
async fn editing_a_remote_file_fetches_it_and_sends_every_save_back() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let _queue = client(&mut daemon).await;
    let conn = daemon.conn().await;
    let edit = EditProxy::new(&conn).await.expect("edit proxy");

    // In `uploads/`, never the sandbox root: a neighbouring test asserts the
    // root's contents exactly, on purpose, and tests in a binary run in
    // parallel.
    let remote = format!("{}/uploads/edit-{}.conf", rig.sandbox, std::process::id());
    fs::write(&remote, "listen 80;\n").expect("seed the file");

    let (id, working) = edit
        .begin("spike-direct", &remote)
        .await
        .expect("begin editing");
    let session = wait_for_edit(&edit, &daemon, id, "the first fetch", |s| {
        s.state == "ready"
    })
    .await;
    assert_eq!(session.remote, remote);
    assert_eq!(session.saves, 0);
    assert!(!session.unsent);
    assert_eq!(
        fs::read_to_string(&working).expect("the working copy is on disk"),
        "listen 80;\n",
        "the editor is pointed at the server's own bytes"
    );

    // What an editor does. Written whole, the way one that saves by rename
    // does; the in-place case is what `edit.rs`'s stability rule is for and is
    // unit-tested there.
    fs::write(&working, "listen 8080;\n").expect("edit the working copy");
    let session = wait_for_edit(&edit, &daemon, id, "the first save", |s| {
        at_rest(s) && s.saves >= 1
    })
    .await;
    assert_eq!(session.state, "ready", "the save failed: {}", session.note);
    assert_eq!(session.saves, 1, "the save went back on its own");
    assert_eq!(
        fs::read_to_string(&remote).expect("read the server's copy"),
        "listen 8080;\n"
    );

    // And again, which is the case a single save cannot prove: the digest the
    // session compares against has to have become the one it just sent, or the
    // second save reports the server as changed by somebody else.
    fs::write(&working, "listen 8443;\n").expect("edit again");
    let session = wait_for_edit(&edit, &daemon, id, "the second save", |s| {
        at_rest(s) && s.saves >= 2
    })
    .await;
    assert_eq!(
        session.saves, 2,
        "a second save is the one that proves the agreement moved: {}",
        session.note
    );
    assert_eq!(
        fs::read_to_string(&remote).expect("read the server's copy"),
        "listen 8443;\n"
    );

    // Nothing unsent, so ending it takes the working copy away.
    assert_eq!(
        edit.end(id).await.expect("end"),
        "",
        "a clean session leaves nothing behind"
    );
    assert!(!Path::new(&working).exists());
    fs::remove_file(&remote).ok();
}

#[tokio::test]
async fn a_save_will_not_overwrite_a_copy_that_changed_underneath_it() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let _queue = client(&mut daemon).await;
    let conn = daemon.conn().await;
    let edit = EditProxy::new(&conn).await.expect("edit proxy");

    let remote = format!("{}/uploads/stale-{}.conf", rig.sandbox, std::process::id());
    fs::write(&remote, "mine\n").expect("seed the file");

    let (id, working) = edit
        .begin("spike-direct", &remote)
        .await
        .expect("begin editing");
    wait_for_edit(&edit, &daemon, id, "the first fetch", |s| {
        s.state == "ready"
    })
    .await;

    // Somebody else edits the server's copy while this session has it open.
    fs::write(&remote, "THEIRS, and not to be lost\n").expect("change it underneath");
    fs::write(&working, "my careful edit\n").expect("edit the working copy");

    let session = wait_for_edit(&edit, &daemon, id, "the save to be judged", |s| {
        s.state == "stale" || (s.state == "ready" && s.saves >= 1)
    })
    .await;
    assert_eq!(
        session.state, "stale",
        "a save must not replace a copy that is no longer the one it fetched"
    );
    assert!(
        session.note.contains("changed on the server"),
        "and it has to say which of the several reasons it is: {}",
        session.note
    );
    assert_eq!(
        fs::read_to_string(&remote).expect("read the server's copy"),
        "THEIRS, and not to be lost\n",
        "the other person's work is untouched"
    );
    assert!(session.unsent, "and ours is still ours to deal with");
    assert_eq!(
        fs::read_to_string(&working).expect("the working copy survived"),
        "my careful edit\n"
    );

    // Ending it keeps the file, because the server has not got it.
    let kept = edit.end(id).await.expect("end");
    assert_eq!(kept, working, "the caller is told where the work is");
    assert!(Path::new(&working).exists());
    fs::remove_dir_all(Path::new(&working).parent().unwrap()).ok();
    fs::remove_file(&remote).ok();
}

#[tokio::test]
async fn opening_the_server_version_keeps_our_edits_and_reestablishes_the_guard() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let _queue = client(&mut daemon).await;
    let conn = daemon.conn().await;
    let edit = EditProxy::new(&conn).await.expect("edit proxy");
    let remote = format!("{}/uploads/reload-{}.conf", rig.sandbox, std::process::id());
    fs::write(&remote, "original").unwrap();
    let (id, old) = edit.begin("spike-direct", &remote).await.unwrap();
    wait_for_edit(&edit, &daemon, id, "fetch", |s| s.state == "ready").await;
    assert!(
        edit.reload(id).await.is_err(),
        "a quiet session is not a refused save"
    );
    fs::write(&remote, "their new version").unwrap();
    fs::write(&old, "my unsent changes").unwrap();
    wait_for_edit(&edit, &daemon, id, "refusal", |s| s.state == "stale").await;

    let (next, working) = edit.reload(id).await.unwrap();
    assert_ne!(id, next);
    assert_ne!(working, old);
    assert!(
        edit.reload(id).await.is_err(),
        "a duplicate request cannot fetch twice"
    );
    let ready = wait_for_edit(&edit, &daemon, next, "server version", |s| {
        s.state == "ready"
    })
    .await;
    assert_eq!(ready.kept, vec![old.clone()]);
    assert_eq!(fs::read_to_string(&working).unwrap(), "their new version");
    assert_eq!(fs::read_to_string(&old).unwrap(), "my unsent changes");
    assert_eq!(edit.list().await.unwrap().len(), 1);

    // An old editor buffer may still be open. Only the new working copy is watched.
    fs::write(&old, "a late save from the old editor").unwrap();
    fs::write(&working, "merged with their new version").unwrap();
    wait_for_edit(&edit, &daemon, next, "save after recovery", |s| {
        at_rest(s) && s.saves == 1
    })
    .await;
    assert_eq!(
        fs::read_to_string(&remote).unwrap(),
        "merged with their new version"
    );

    // The freshly fetched digest is the new baseline, and subsequent server
    // changes still refuse. Recovery must never turn into unconditional overwrite.
    fs::write(&remote, "another server change").unwrap();
    fs::write(&working, "another local edit").unwrap();
    wait_for_edit(&edit, &daemon, next, "second refusal", |s| {
        s.state == "stale"
    })
    .await;
    assert_eq!(
        fs::read_to_string(&remote).unwrap(),
        "another server change"
    );
    // A recovery download may fail too. It must leave both editors' paths
    // untouched, and the failed recovery must itself offer another attempt.
    fs::remove_file(&remote).unwrap();
    let (failed, missing) = edit.reload(next).await.unwrap();
    let failure = wait_for_edit(&edit, &daemon, failed, "failed recovery", |s| {
        s.state == "failed"
    })
    .await;
    assert_eq!(failure.kept, vec![old.clone(), working.clone()]);
    assert_eq!(fs::read_to_string(&working).unwrap(), "another local edit");
    fs::write(&remote, "restored on server").unwrap();
    let (last, _) = edit.reload(failed).await.unwrap();
    let recovered = wait_for_edit(&edit, &daemon, last, "recovery retry", |s| {
        s.state == "ready"
    })
    .await;
    assert_eq!(
        recovered.kept,
        vec![old.clone(), working.clone()],
        "do not advertise a missing file as kept"
    );
    assert_eq!(edit.end(last).await.unwrap(), "");
    assert_eq!(fs::read_to_string(&working).unwrap(), "another local edit");
    fs::remove_dir_all(Path::new(&missing).parent().unwrap()).ok();
    assert_eq!(
        fs::read_to_string(&old).unwrap(),
        "a late save from the old editor"
    );
    fs::remove_dir_all(Path::new(&old).parent().unwrap()).ok();
    fs::remove_dir_all(Path::new(&working).parent().unwrap()).ok();
    fs::remove_file(remote).ok();
}

#[tokio::test]
async fn asking_to_edit_an_open_file_again_is_the_same_session() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let _queue = client(&mut daemon).await;
    let conn = daemon.conn().await;
    let edit = EditProxy::new(&conn).await.expect("edit proxy");

    let remote = format!("{}/uploads/twice-{}.conf", rig.sandbox, std::process::id());
    fs::write(&remote, "once\n").expect("seed the file");

    let (first, path) = edit.begin("spike-direct", &remote).await.expect("begin");
    wait_for_edit(&edit, &daemon, first, "the first fetch", |s| {
        s.state == "ready"
    })
    .await;
    fs::write(&path, "unsent work\n").expect("edit");

    let (again, same) = edit
        .begin("spike-direct", &remote)
        .await
        .expect("begin again");
    assert_eq!((first, &path), (again, &same));
    assert_eq!(
        edit.list().await.expect("list").len(),
        1,
        "a second ask must not fetch over the copy being typed into"
    );
    assert_eq!(
        fs::read_to_string(&path).expect("read"),
        "unsent work\n",
        "and it must certainly not overwrite it"
    );

    edit.end(first).await.ok();
    fs::remove_dir_all(Path::new(&path).parent().unwrap()).ok();
    fs::remove_file(&remote).ok();
}

#[tokio::test]
async fn editing_works_for_someone_who_keeps_no_previous_versions() {
    // "Keep replaced files: 0" is a legitimate choice about a disk, and it must
    // not silently turn editing in place off. It nearly did: the check reads the
    // copy the engine fetches for the *undo*, and with the ceiling at zero there
    // is never one — so every save was refused, with a message about a setting
    // that has nothing to do with editing.
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn_keeping(&rig, 0);
    let _queue = client(&mut daemon).await;
    let conn = daemon.conn().await;
    let edit = EditProxy::new(&conn).await.expect("edit proxy");

    let remote = format!("{}/uploads/nokeep-{}.conf", rig.sandbox, std::process::id());
    fs::write(&remote, "before\n").expect("seed the file");

    let (id, working) = edit.begin("spike-direct", &remote).await.expect("begin");
    wait_for_edit(&edit, &daemon, id, "the first fetch", |s| {
        s.state == "ready"
    })
    .await;
    fs::write(&working, "after\n").expect("edit");

    let session = wait_for_edit(&edit, &daemon, id, "the save", |s| {
        at_rest(s) && s.saves >= 1
    })
    .await;
    assert_eq!(
        session.state, "ready",
        "keeping nothing must not stop a save: {}",
        session.note
    );
    assert_eq!(
        fs::read_to_string(&remote).expect("read the server's copy"),
        "after\n"
    );

    // And the guard still holds — the check has its own copy, so it is exact
    // even when nothing is being kept.
    fs::write(&remote, "somebody else\n").expect("change it underneath");
    fs::write(&working, "and again\n").expect("edit again");
    let session = wait_for_edit(&edit, &daemon, id, "the second save to be judged", |s| {
        s.state == "stale" || (s.state == "ready" && s.saves >= 2)
    })
    .await;
    assert_eq!(
        session.state, "stale",
        "the guard is not weaker for someone keeping nothing"
    );
    assert_eq!(
        fs::read_to_string(&remote).expect("read the server's copy"),
        "somebody else\n"
    );

    edit.end(id).await.ok();
    fs::remove_dir_all(Path::new(&working).parent().unwrap()).ok();
    fs::remove_file(&remote).ok();
}

#[tokio::test]
async fn a_save_that_keeps_failing_does_not_fill_the_queue() {
    // The loop this proves is gone: the engine gives up, the session goes to
    // `Failed`, nothing about the working copy has changed — so the next poll
    // offers the same save again, once a second, for ever. Each attempt is a
    // *new* queue job, so the engine's own retry limit never applies across
    // them and the persisted queue grows without bound.
    //
    // The way in is the file being removed on the server, which is one of the
    // refusals that is *not* a staleness (nothing changed; there is nothing
    // there) and so leaves the session watching.
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let queue = client(&mut daemon).await;
    let conn = daemon.conn().await;
    let edit = EditProxy::new(&conn).await.expect("edit proxy");

    let remote = format!("{}/uploads/vanish-{}.conf", rig.sandbox, std::process::id());
    fs::write(&remote, "here for now\n").expect("seed the file");

    let (id, working) = edit.begin("spike-direct", &remote).await.expect("begin");
    wait_for_edit(&edit, &daemon, id, "the first fetch", |s| {
        s.state == "ready"
    })
    .await;

    // Gone from the server, and edited here. The save has nothing to check
    // against and nothing to replace.
    fs::remove_file(&remote).expect("remove it on the server");
    fs::write(&working, "typed anyway\n").expect("edit");

    let session = wait_for_edit(&edit, &daemon, id, "the save to fail", |s| {
        s.state == "failed" || (s.state == "ready" && s.saves >= 1)
    })
    .await;
    assert_eq!(
        session.state, "failed",
        "a save with nothing on the server to check against cannot go: {}",
        session.note
    );
    assert!(
        session.note.contains("no longer on the server"),
        "and it says which of the refusals it is: {}",
        session.note
    );

    // Now the actual assertion. Several polls' worth of time passes with
    // nothing touching the working copy; the queue must not grow.
    let after_first = queue.list().await.expect("list").len();
    tokio::time::sleep(Duration::from_secs(6)).await;
    let later = queue.list().await.expect("list").len();
    assert_eq!(
        later, after_first,
        "six seconds is six polls — a session that re-queued a doomed save on each \
         would have added at least five jobs"
    );
    assert!(
        Path::new(&working).exists(),
        "and the user's work is still where they left it"
    );

    edit.end(id).await.ok();
    fs::remove_dir_all(Path::new(&working).parent().unwrap()).ok();
}

#[tokio::test]
async fn idle_server_changes_are_noticed_without_saving_or_queue_jobs() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let queue = client(&mut daemon).await;
    let conn = daemon.conn().await;
    let edit = EditProxy::new(&conn).await.expect("edit proxy");
    let remote = format!("{}/uploads/idle-{}.conf", rig.sandbox, std::process::id());
    fs::write(&remote, "original").unwrap();
    let (id, old) = edit.begin("spike-direct", &remote).await.unwrap();
    wait_for_edit(&edit, &daemon, id, "fetch", |s| s.state == "ready").await;
    let jobs = queue.list().await.unwrap().len();
    // Equal size: metadata alone must not decide that the copies still match.
    fs::write(&remote, "external").unwrap();
    let stale = wait_for_edit(&edit, &daemon, id, "idle observation", |s| {
        s.state == "stale"
    })
    .await;
    assert_eq!(stale.saves, 0);
    assert_eq!(
        queue.list().await.unwrap().len(),
        jobs,
        "checks do not make queue rows"
    );
    assert_eq!(fs::read_to_string(&old).unwrap(), "original");
    let (next, working) = edit.reload(id).await.unwrap();
    wait_for_edit(&edit, &daemon, next, "recovery", |s| s.state == "ready").await;
    fs::write(&old, "unsaved editor buffer written late").unwrap();
    fs::write(&working, "merged").unwrap();
    wait_for_edit(&edit, &daemon, next, "guarded save", |s| {
        at_rest(s) && s.saves == 1
    })
    .await;
    assert_eq!(fs::read_to_string(&remote).unwrap(), "merged");
    assert_eq!(
        fs::read_to_string(&old).unwrap(),
        "unsaved editor buffer written late"
    );
    // Deletion is observed independently of an attempted local save as well.
    fs::remove_file(&remote).unwrap();
    wait_for_edit(&edit, &daemon, next, "idle deletion", |s| {
        s.state == "stale"
    })
    .await;
    assert_eq!(edit.end(next).await.unwrap(), working);
    assert_eq!(fs::read_to_string(&working).unwrap(), "merged");
    fs::remove_dir_all(Path::new(&working).parent().unwrap()).unwrap();
    fs::remove_dir_all(Path::new(&old).parent().unwrap()).unwrap();
}

#[zbus::proxy(
    interface = "io.owlery.Automation1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Automation {
    fn add(&self, spec: &str) -> zbus::Result<u64>;
    fn list(&self) -> zbus::Result<String>;
    fn set_enabled(&self, id: u64, enabled: bool) -> zbus::Result<()>;
    fn run_now(&self, id: u64) -> zbus::Result<()>;
    fn remove(&self, id: u64) -> zbus::Result<()>;
}

async fn automations(proxy: &AutomationProxy<'_>) -> Vec<owlery_daemon::automation::View> {
    serde_json::from_str(&proxy.list().await.expect("list automations")).expect("automation views")
}

async fn wait_for_file(path: &Path, expected: &str, daemon: &Daemon, seconds: u64) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if fs::read_to_string(path).ok().as_deref() == Some(expected) {
            return;
        }
        tokio::time::sleep(POLL).await;
    }
    panic!(
        "{} did not become {expected:?}; got {:?}\n{}",
        path.display(),
        fs::read_to_string(path),
        daemon.log()
    );
}

impl Daemon {
    fn restart(&mut self, rig: &Rig) {
        self.restart_with_config(&rig.ssh_config);
    }

    fn restart_with_config(&mut self, config: &Path) {
        self.child.kill().expect("stop daemon");
        self.child.wait().expect("reap daemon");
        let root = self._scratch.path();
        let out = fs::OpenOptions::new()
            .append(true)
            .open(&self.log)
            .expect("append daemon log");
        let err = out.try_clone().unwrap();
        self.child = Command::new(env!("CARGO_BIN_EXE_owlery-daemon"))
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("temporary"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("TZ", "UTC")
            .env("OWLERY_SSH_CONFIG", config)
            .env("OWLERY_TEST_ANY_CALLER", "1")
            .env("OWLERY_LOG", "debug")
            .env("DBUS_SESSION_BUS_ADDRESS", self.bus.address())
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .spawn()
            .expect("restart daemon");
    }
}

#[tokio::test]
async fn scheduled_sync_recurs_after_restart_and_keeps_unapproved_destinations() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let _queue = client(&mut daemon).await;
    let conn = daemon.conn().await;
    let proxy = AutomationProxy::new(&conn).await.unwrap();
    let local = tempfile::tempdir().unwrap();
    let remote = PathBuf::from(format!(
        "{}/uploads/scheduled-{}",
        rig.sandbox,
        std::process::id()
    ));
    fs::create_dir_all(&remote).unwrap();
    fs::write(local.path().join("first.txt"), "initial scheduled copy").unwrap();
    fs::write(
        local.path().join("keep.txt"),
        "local replacement must be held",
    )
    .unwrap();
    fs::write(remote.join("keep.txt"), "SERVER").unwrap();
    let spec = serde_json::json!({"name":"Scheduled test", "host":"spike-direct",
        "local_root":local.path().to_string_lossy(), "remote_root":remote.to_string_lossy(),
        "direction":"upload", "trigger":{"kind":"interval", "seconds":60},
        "excludes":[], "allow_overwrite":false});
    let id = proxy.add(&spec.to_string()).await.unwrap();
    wait_for_file(
        &remote.join("first.txt"),
        "initial scheduled copy",
        &daemon,
        25,
    )
    .await;
    assert_eq!(
        fs::read_to_string(remote.join("keep.txt")).unwrap(),
        "SERVER"
    );
    // Let the runner publish its next due time, rather than restarting between
    // a transfer committing and the runner acknowledging it.
    let deadline = Instant::now() + Duration::from_secs(10);
    let next = loop {
        let view = automations(&proxy)
            .await
            .into_iter()
            .find(|v| v.id == id)
            .unwrap();
        if view.last_run.is_some() && view.next_run.is_some() {
            break view.next_run;
        }
        assert!(
            Instant::now() < deadline,
            "run did not settle: {}",
            view.status
        );
        tokio::time::sleep(POLL).await;
    };
    fs::write(
        local.path().join("later.txt"),
        "recurring copy after restart",
    )
    .unwrap();
    daemon.restart(&rig);
    let _queue = client(&mut daemon).await;
    let restored = automations(&proxy).await;
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].id, id);
    assert!(restored[0].enabled);
    assert_eq!(restored[0].next_run, next, "restart preserves the schedule");
    // No RunNow call: this must be a real recurring scheduled run.
    wait_for_file(
        &remote.join("later.txt"),
        "recurring copy after restart",
        &daemon,
        75,
    )
    .await;
    assert_eq!(
        fs::read_to_string(remote.join("keep.txt")).unwrap(),
        "SERVER"
    );
    proxy.set_enabled(id, false).await.unwrap();
    daemon.restart(&rig);
    let _queue = client(&mut daemon).await;
    assert!(
        !automations(&proxy).await[0].enabled,
        "pause survives restart"
    );
    proxy.remove(id).await.unwrap();
    assert!(automations(&proxy).await.is_empty());
    fs::remove_dir_all(remote).unwrap();
}

#[tokio::test]
async fn watched_sync_debounces_local_changes_obeys_excludes_and_can_be_paused() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let _queue = client(&mut daemon).await;
    let conn = daemon.conn().await;
    let proxy = AutomationProxy::new(&conn).await.unwrap();
    let local = tempfile::tempdir().unwrap();
    let remote = PathBuf::from(format!(
        "{}/uploads/watched-{}",
        rig.sandbox,
        std::process::id()
    ));
    fs::create_dir_all(&remote).unwrap();
    fs::write(local.path().join("first.txt"), "watch initial").unwrap();
    fs::write(local.path().join("ignored.log"), "never upload").unwrap();
    let spec = serde_json::json!({"name":"Watched test", "host":"spike-direct",
        "local_root":local.path().to_string_lossy(), "remote_root":remote.to_string_lossy(),
        "direction":"upload", "trigger":{"kind":"watch", "debounce_seconds":2},
        "excludes":["*.log"], "allow_overwrite":true});
    let id = proxy.add(&spec.to_string()).await.unwrap();
    wait_for_file(&remote.join("first.txt"), "watch initial", &daemon, 25).await;
    assert!(!remote.join("ignored.log").exists());
    // A partial write is still moving inside the quiet interval and must not
    // become the uploaded version.
    tokio::time::sleep(Duration::from_secs(2)).await;
    fs::write(local.path().join("first.txt"), "half").unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        fs::read_to_string(remote.join("first.txt")).unwrap(),
        "watch initial"
    );
    fs::write(local.path().join("first.txt"), "finished watched edit").unwrap();
    wait_for_file(
        &remote.join("first.txt"),
        "finished watched edit",
        &daemon,
        25,
    )
    .await;
    proxy.set_enabled(id, false).await.unwrap();
    fs::write(local.path().join("paused.txt"), "wait until resumed").unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!remote.join("paused.txt").exists());
    proxy.set_enabled(id, true).await.unwrap();
    wait_for_file(
        &remote.join("paused.txt"),
        "wait until resumed",
        &daemon,
        25,
    )
    .await;
    let before = automations(&proxy)
        .await
        .into_iter()
        .find(|v| v.id == id)
        .unwrap()
        .last_run
        .unwrap_or(0);
    tokio::time::sleep(Duration::from_secs(1)).await;
    fs::remove_file(local.path().join("first.txt")).unwrap();
    fs::write(local.path().join("observed.txt"), "the later scan happened").unwrap();
    proxy.run_now(id).await.unwrap();
    wait_for_file(
        &remote.join("observed.txt"),
        "the later scan happened",
        &daemon,
        25,
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let view = automations(&proxy)
            .await
            .into_iter()
            .find(|v| v.id == id)
            .unwrap();
        if view.last_run.is_some_and(|t| t > before) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "later scan did not complete: {}",
            view.status
        );
        tokio::time::sleep(POLL).await;
    }
    assert_eq!(
        fs::read_to_string(remote.join("first.txt")).unwrap(),
        "finished watched edit"
    );
    assert!(!remote.join("ignored.log").exists());
    proxy.remove(id).await.unwrap();
    assert!(automations(&proxy).await.is_empty());
    fs::remove_dir_all(remote).unwrap();
}

#[tokio::test]
async fn automation_refuses_destinations_changed_while_uploads_or_downloads_are_moving() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon =
        Daemon::spawn_with_settings(&rig, r#"{"speed_limits_on":true,"speed_limit_kb":64}"#);
    let queue = client(&mut daemon).await;
    let conn = daemon.conn().await;
    let proxy = AutomationProxy::new(&conn).await.unwrap();
    for direction in ["upload", "download"] {
        for existing in [false, true] {
            let local = tempfile::tempdir().unwrap();
            let remote = PathBuf::from(format!(
                "{}/uploads/guard-moving-{direction}-{existing}-{}",
                rig.sandbox,
                std::process::id()
            ));
            fs::create_dir_all(&remote).unwrap();
            let local_file = local.path().join("file.bin");
            let remote_file = remote.join("file.bin");
            let (source, destination) = if direction == "upload" {
                (&local_file, &remote_file)
            } else {
                (&remote_file, &local_file)
            };
            if existing {
                fs::write(destination, "the old destination").unwrap();
                fs::File::open(destination)
                    .unwrap()
                    .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(60))
                    .unwrap();
            }
            fs::write(source, vec![b'x'; 512 * 1024]).unwrap();
            let spec = serde_json::json!({"name":format!("Guard {direction} {existing}"),
                "host":"spike-direct", "local_root":local.path().to_string_lossy(),
                "remote_root":remote.to_string_lossy(), "direction":direction,
                "trigger":{"kind":"interval","seconds":3600},"excludes":[],"allow_overwrite":true});
            let id = proxy.add(&spec.to_string()).await.unwrap();
            let deadline = Instant::now() + JOB_TIMEOUT;
            let job_id = loop {
                let jobs = queue.list().await.unwrap();
                if let Some(job) = jobs.iter().find(|j| {
                    j.remote == remote_file.to_string_lossy()
                        && j.state == "running"
                        && j.bytes_done > 0
                        && j.bytes_done < j.bytes_total
                }) {
                    break job.id;
                }
                assert!(
                    Instant::now() < deadline,
                    "never observed a partial {direction}: {jobs:?}\n{}",
                    daemon.log()
                );
                tokio::time::sleep(POLL).await;
            };
            // This is after the initial precondition, during the network wait.
            // Neither an addition nor an authorized older-file replacement may
            // overwrite this newer content when its last byte arrives.
            fs::write(destination, "written by somebody else during transfer").unwrap();
            let deadline = Instant::now() + JOB_TIMEOUT;
            loop {
                let jobs = queue.list().await.unwrap();
                if let Some(job) = jobs.iter().find(|j| j.id == job_id) {
                    assert_ne!(
                        job.state, "done",
                        "a late destination must refuse the {direction}"
                    );
                }
                let view = automations(&proxy)
                    .await
                    .into_iter()
                    .find(|v| v.id == id)
                    .unwrap();
                // Automation retires terminal queue rows, so its durable run
                // result is the assertion, not a fleeting failed row.
                if view.last_run.is_some() {
                    assert!(
                        view.status.starts_with("Stopped:"),
                        "late destination was not refused: {}",
                        view.status
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "guard did not settle: {view:?}\n{}",
                    daemon.log()
                );
                tokio::time::sleep(POLL).await;
            }
            assert_eq!(
                fs::read_to_string(destination).unwrap(),
                "written by somebody else during transfer"
            );
            proxy.remove(id).await.unwrap();
            fs::remove_dir_all(remote).unwrap();
        }
    }
}

#[tokio::test]
async fn bandwidth_window_holds_queued_and_active_transfers_then_resumes() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let minute = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 60
        % 1440) as u16;
    let closed = serde_json::json!({"speed_limits_on":true,"speed_limit_kb":64,"bandwidth_schedule":{
        "enabled":true,"start_minute":(minute+10)%1440,"end_minute":(minute+11)%1440,"limit_kb":0,"pause_outside":true}}).to_string();
    let open = r#"{"speed_limits_on":true,"speed_limit_kb":64,"bandwidth_schedule":{"enabled":true,"start_minute":0,"end_minute":0,"limit_kb":0,"pause_outside":true}}"#;
    let mut daemon = Daemon::spawn_with_settings(&rig, &closed);
    let proxy = client(&mut daemon).await;
    let local = daemon._scratch.path().join("scheduled.bin");
    let settings = daemon._scratch.path().join("config/owlery/settings.json");
    fs::write(&local, vec![b'w'; 1024 * 1024]).unwrap();
    let remote = format!("{}/uploads/window-{}.bin", rig.sandbox, std::process::id());
    let id = proxy
        .enqueue("upload", "spike-direct", &local.to_string_lossy(), &remote)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        proxy
            .list()
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.id == id)
            .unwrap()
            .state,
        "queued"
    );
    assert!(!Path::new(&remote).exists());
    fs::write(&settings, open).unwrap();
    let deadline = Instant::now() + JOB_TIMEOUT;
    loop {
        let job = proxy
            .list()
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.id == id)
            .unwrap();
        if job.state == "running" && job.bytes_done > 0 && job.bytes_done < job.bytes_total {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never began transfer: {}",
            daemon.log()
        );
        tokio::time::sleep(POLL).await;
    }
    fs::write(&settings, &closed).unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = proxy
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .unwrap()
        .bytes_done;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = proxy
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.id == id)
        .unwrap();
    assert_eq!(
        after.bytes_done, before,
        "window pause must stop bytes, not merely new jobs"
    );
    assert_eq!(
        after.state, "running",
        "schedule must not turn into a manual pause"
    );
    fs::write(&settings, open).unwrap();
    assert_eq!(wait_until_terminal(&proxy, &daemon, id).await.state, "done");
    assert_eq!(fs::read(&remote).unwrap(), fs::read(&local).unwrap());
    fs::remove_file(remote).unwrap();
}

#[tokio::test]
async fn cancelling_a_connect_retires_its_prompt_and_the_next_job_asks_again() {
    let Some(rig) = rig() else { return };
    let Some(locked) = locked_key(&rig) else {
        return;
    };
    let Some(ftp_root) = ftp_rig(&rig) else {
        return;
    };
    let _bus = BUS.lock().await;
    for ssh in [true, false] {
        let mut daemon = if ssh {
            Daemon::spawn_with_config(&rig, &locked.config)
        } else {
            Daemon::spawn(&rig)
        };
        let queue = client(&mut daemon).await;
        let secrets = SecretsProxy::new(queue.inner().connection()).await.unwrap();
        let mut prompts = secrets.receive_secret_needed().await.unwrap();
        let local = daemon._scratch.path().join("cancel-connect.txt");
        fs::write(&local, "after cancelling a credential request").unwrap();
        let name = format!("cancel-connect-{ssh}-{}.txt", std::process::id());
        let remote = if ssh {
            format!("{}/uploads/{name}", rig.sandbox)
        } else {
            format!("/ftp/uploads/{name}")
        };
        let host = if ssh {
            "locked"
        } else {
            "ftp://owlery@127.0.0.1:2121"
        };
        let first = queue
            .enqueue("upload", host, &local.to_string_lossy(), &remote)
            .await
            .unwrap();
        let signal = tokio::time::timeout(Duration::from_secs(15), prompts.next())
            .await
            .unwrap()
            .unwrap();
        let original = *signal.args().unwrap().id();
        queue.cancel(first).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while secrets.pending().await.unwrap().contains(&original) {
            assert!(
                Instant::now() < deadline,
                "cancelled prompt survived: {}",
                daemon.log()
            );
            tokio::time::sleep(POLL).await;
        }
        assert!(secrets
            .provide_secret(original, "late answer", false)
            .await
            .is_err());
        let next = queue
            .enqueue("upload", host, &local.to_string_lossy(), &remote)
            .await
            .unwrap();
        let signal = tokio::time::timeout(Duration::from_secs(15), prompts.next())
            .await
            .unwrap()
            .unwrap();
        let fresh = *signal.args().unwrap().id();
        assert_ne!(fresh, original);
        secrets
            .provide_secret(fresh, if ssh { locked.passphrase } else { "owlery" }, false)
            .await
            .unwrap();
        let result = wait_until_terminal(&queue, &daemon, next).await;
        assert_eq!(result.state, "done", "{}\n{}", result.detail, daemon.log());
        let landed = if ssh {
            PathBuf::from(&remote)
        } else {
            ftp_root.join("uploads").join(name)
        };
        assert_eq!(
            fs::read_to_string(&landed).unwrap(),
            "after cancelling a credential request"
        );
        fs::remove_file(landed).unwrap();
    }
}

#[tokio::test]
async fn a_replacement_leaves_unrelated_siblings_alone() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("local");
    let remote = dir.path().join("server");
    for (src, dst, direction) in [(&local, &remote, "upload"), (&remote, &local, "download")] {
        fs::write(src, b"now").unwrap();
        fs::write(dst, b"before").unwrap();
        fs::write(dst.with_extension("filepart"), b"unrelated work").unwrap();
        fs::write(dst.with_extension("filepart.http-etag"), b"also unrelated").unwrap();
        let id = proxy
            .enqueue(
                direction,
                "spike-direct",
                local.to_str().unwrap(),
                remote.to_str().unwrap(),
            )
            .await
            .unwrap();
        let job = wait_until_terminal(&proxy, &daemon, id).await;
        assert_eq!(job.state, "done", "{job:?}");
        assert_eq!(fs::read(dst).unwrap(), b"now");
        assert_eq!(
            fs::read(dst.with_extension("filepart")).unwrap_or_default(),
            b"unrelated work"
        );
        assert_eq!(
            fs::read(dst.with_extension("filepart.http-etag")).unwrap_or_default(),
            b"also unrelated"
        );
    }
}

#[tokio::test]
async fn a_queued_transfer_refuses_to_follow_a_redirected_source_folder() {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn(&rig);
    let proxy = client(&mut daemon).await;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let selected = dir.path().join("selected");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("notes"), b"different folder").unwrap();
    std::os::unix::fs::symlink(&source, &selected).unwrap();
    let alias = selected.join("notes");
    let destination = dir.path().join("destination");
    for (direction, local, remote) in [
        ("upload-new", &alias, &destination),
        ("download-new", &destination, &alias),
    ] {
        let id = proxy
            .enqueue(
                direction,
                "spike-direct",
                local.to_str().unwrap(),
                remote.to_str().unwrap(),
            )
            .await
            .unwrap();
        let job = wait_until_terminal(&proxy, &daemon, id).await;
        assert_eq!(job.state, "failed", "{direction}: {job:?}");
        assert!(!destination.exists());
        assert!(!job.will_retry);
    }
}

#[tokio::test]
async fn a_move_to_a_free_name_refuses_a_file_that_appears_during_transfer() {
    save_during_move(MoveEdit::Destination).await;
}

#[tokio::test]
async fn a_move_keeps_a_new_version_saved_over_the_source_during_transfer() {
    save_during_move(MoveEdit::Source).await;
}

#[tokio::test]
async fn a_paused_move_cannot_start_over_with_a_replacement_source() {
    save_during_move(MoveEdit::PausedSource).await;
}

enum MoveEdit {
    Source,
    Destination,
    PausedSource,
}

async fn save_during_move(edit: MoveEdit) {
    let Some(rig) = rig() else { return };
    let _bus = BUS.lock().await;
    let mut daemon = Daemon::spawn_with_settings(
        &rig,
        r#"{"theme":"system","save_passwords":true,"speed_limits_on":true,"speed_limit_kb":256}"#,
    );
    let proxy = client(&mut daemon).await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("local");
    let remote = dir.path().join("server");
    let bytes = vec![b'x'; 1_000_000];
    for uploading in [true, false] {
        let (src, dst, direction) = if uploading {
            (&local, &remote, "upload-new")
        } else {
            (&remote, &local, "download-new")
        };
        fs::write(src, &bytes).unwrap();
        let id = proxy
            .enqueue_move(
                direction,
                "spike-direct",
                local.to_str().unwrap(),
                remote.to_str().unwrap(),
            )
            .await
            .unwrap();
        let deadline = Instant::now() + JOB_TIMEOUT;
        loop {
            let job = proxy
                .list()
                .await
                .unwrap()
                .into_iter()
                .find(|j| j.id == id)
                .unwrap();
            if job.state == "running" && job.bytes_done > 0 {
                break;
            }
            assert!(
                Instant::now() < deadline && job.state != "failed" && job.state != "done",
                "no progress: {job:?}\n{}",
                daemon.log()
            );
            tokio::time::sleep(POLL).await;
        }
        if matches!(edit, MoveEdit::PausedSource) {
            proxy.pause(id).await.unwrap();
            tokio::time::sleep(Duration::from_millis(600)).await;
            // A different size also makes the server-side change visible
            // on SFTP servers which do not expose inode identity.
            let saved = b"another file in the old place";
            let tmp = dir.path().join("save");
            fs::write(&tmp, saved).unwrap();
            fs::rename(tmp, src).unwrap();
            proxy.resume(id).await.unwrap();
            let job = wait_until_terminal(&proxy, &daemon, id).await;
            assert_eq!(job.state, "failed", "{job:?}");
            assert!(
                !job.will_retry && job.detail.contains("original"),
                "{job:?}"
            );
            assert_eq!(fs::read(src).unwrap(), saved);
            assert!(!dst.exists());
            proxy.cancel(id).await.unwrap();
            fs::remove_file(src).unwrap();
            continue;
        }
        if matches!(edit, MoveEdit::Source) {
            // Simulate a safe editor save: a fresh inode, even with the same
            // length and timestamp as the file the transfer opened.
            let tmp = dir.path().join("save");
            let saved = vec![b'y'; bytes.len()];
            fs::write(&tmp, &saved).unwrap();
            fs::File::open(&tmp)
                .unwrap()
                .set_modified(fs::metadata(src).unwrap().modified().unwrap())
                .unwrap();
            fs::rename(tmp, src).unwrap();
            let job = wait_until_terminal(&proxy, &daemon, id).await;
            assert_eq!(job.state, "failed", "late save lost: {job:?}");
            assert!(
                !job.will_retry && job.detail.contains("original"),
                "{job:?}"
            );
            assert!(fs::read(src).unwrap() == saved);
            assert!(fs::read(dst).unwrap() == bytes);
        } else {
            fs::write(dst, b"another editor saved this").unwrap();
            let job = wait_until_terminal(&proxy, &daemon, id).await;
            assert_eq!(job.state, "failed", "late destination overwritten: {job:?}");
            assert!(
                !job.will_retry && job.detail.contains("appeared"),
                "{job:?}"
            );
            assert_eq!(fs::read(dst).unwrap(), b"another editor saved this");
            assert!(fs::read(src).unwrap() == bytes);
        }
        fs::remove_file(src).unwrap();
        fs::remove_file(dst).unwrap();
    }
}
