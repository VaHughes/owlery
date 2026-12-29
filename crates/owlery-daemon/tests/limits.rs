// SPDX-License-Identifier: GPL-3.0-or-later

//! Speed limits, end to end: the real daemon binary, a settings file, and the
//! local SFTP rig.
//!
//! The arithmetic is unit-tested in `limit::Limiter` and the combination rule in
//! `owlery_settings`. What neither can reach is the only thing that makes the
//! feature real — that the cap in the file actually slows a transfer down, and
//! that the speed the queue reports while it does is the speed the wire
//! achieved rather than the number the user typed. Both of those are wiring, and
//! wiring is what silently does not exist.
//!
//! There is no chaos proxy here on purpose. `reconnect.rs` needs one because it
//! is measuring a rate the rig is too fast to produce; this file is measuring
//! *our own* throttle, so introducing a second one would mean the test could
//! pass with ours doing nothing.
//!
//! The harness (Drop-guarded daemon, serializing bus mutex, poll-don't-sleep,
//! skip when the rig is down) mirrors `e2e.rs` and `reconnect.rs`. Duplicated
//! rather than shared for the same reason they are: each integration-test binary
//! compiles alone, and this one's daemon needs a settings file the others do not
//! write.

use owlery_daemon::service::JobView;
use owlery_daemon::BUS_NAME;
use owlery_testkit::bus::PrivateBus;
use owlery_testkit::rig::{self, RIG_PORT};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// setup.sh writes exactly this many bytes into the rig's `app.js`.
const FILE_SIZE: u64 = 2_400_000;

/// The cap under test, in the settings file's own unit.
///
/// 409 600 B/s, so the rig's 2.4 MB file takes about six seconds — long enough
/// that a machine having a bad moment cannot account for it, short enough that
/// nobody minds the test.
const CAP_KB: u64 = 400;
const CAP_BYTES: u64 = CAP_KB * 1024;

/// What "the cap is working" and "the cap is not working" are separated by.
///
/// The same file on loopback with nothing in its way arrives in well under a
/// second, and paced it takes about six. Four seconds is nowhere near either.
const SLOW: Duration = Duration::from_secs(4);

const DONE_TIMEOUT: Duration = Duration::from_secs(60);
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

/// Serializes the tests. Each daemon has its own private bus, but they share
/// the rig, and the chaos proxy and speed-limit timings assume one at a time.
static BUS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[zbus::proxy(
    interface = "io.owlery.Queue1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Queue {
    fn enqueue(&self, direction: &str, host: &str, local: &str, remote: &str) -> zbus::Result<u64>;
    fn list(&self) -> zbus::Result<Vec<JobView>>;
    fn pause(&self, id: u64) -> zbus::Result<()>;
}

/// The daemon under test, killed on drop.
struct Daemon {
    child: Child,
    log: PathBuf,
    _scratch: tempfile::TempDir,
    /// This daemon's own session bus: see `owlery_testkit::bus` for why it never
    /// uses the real one. Dropped after `child` is killed, in `Drop`.
    bus: PrivateBus,
}

impl Daemon {
    /// `settings` is the body of the scratch `settings.json`.
    ///
    /// `XDG_CONFIG_HOME` and not merely `HOME`: it is exported in a desktop
    /// session and wins, so a harness that sets only `HOME` would point the
    /// daemon at the developer's real settings — and this test would then be
    /// asserting something about whoever ran it, which for a *speed* limit means
    /// a test that hangs for six minutes on the machine of anyone who has capped
    /// their own uploads.
    fn spawn(ssh_config: &Path, settings: &str) -> Self {
        let scratch = tempfile::tempdir().expect("create scratch dir");
        let home = scratch.path().join("home");
        fs::create_dir_all(&home).expect("create scratch home");

        let config = scratch.path().join("config/owlery");
        fs::create_dir_all(&config).expect("create scratch config dir");
        fs::write(config.join("settings.json"), settings).expect("write scratch settings");

        let log = scratch.path().join("daemon.log");
        let out = fs::File::create(&log).expect("create daemon log");
        let err = out.try_clone().expect("clone log handle");

        let bus = PrivateBus::start().expect("start a private session bus");

        let child = Command::new(env!("CARGO_BIN_EXE_owlery-daemon"))
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", scratch.path().join("config"))
            .env("XDG_STATE_HOME", scratch.path().join("state"))
            .env("OWLERY_SSH_CONFIG", ssh_config)
            .env("OWLERY_LOG", "debug")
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
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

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

/// What one download came to: how long it took, and every speed it reported on
/// the way.
struct Run {
    took: Duration,
    rates: Vec<u64>,
}

/// Download the rig's `app.js` under `settings` and watch it go by.
async fn download_under(settings: &str) -> Run {
    let rig = rig::find().expect("checked by the caller");
    let dir = tempfile::tempdir().expect("create test dir");
    // Straight at the rig: no proxy, so the only thing that can slow this
    // transfer down is the daemon itself.
    let ssh_config = rig
        .ssh_config_via(RIG_PORT, dir.path())
        .expect("write ssh_config");

    let mut daemon = Daemon::spawn(&ssh_config, settings);
    let proxy = client(&mut daemon).await;

    let local = dir.path().join("app.js");
    let started = Instant::now();
    let id = proxy
        .enqueue(
            "download",
            "rig",
            &local.to_string_lossy(),
            &rig.sandbox_path("app.js"),
        )
        .await
        .expect("enqueue download");

    let deadline = Instant::now() + DONE_TIMEOUT;
    let mut rates = Vec::new();
    while Instant::now() < deadline {
        let jobs = proxy.list().await.expect("list jobs");
        let job = jobs
            .into_iter()
            .find(|j| j.id == id)
            .expect("job stays listed until it is done");
        match job.state.as_str() {
            "running" => rates.push(job.bytes_per_second),
            "done" => {
                let took = started.elapsed();
                assert_eq!(
                    fs::metadata(&local).expect("downloaded file exists").len(),
                    FILE_SIZE,
                    "a paced transfer must still be a whole transfer"
                );
                return Run { took, rates };
            }
            "failed" => panic!(
                "the download failed: {} — daemon log:\n{}",
                job.detail,
                daemon.log()
            ),
            _ => {}
        }
        tokio::time::sleep(POLL).await;
    }
    panic!(
        "the download never finished within {DONE_TIMEOUT:?} — daemon log:\n{}",
        daemon.log()
    );
}

/// The headline: a cap in the settings file is a transfer that takes longer, and
/// the queue reports the speed it is really achieving.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_download_takes_the_time_the_cap_implies_and_reports_it() {
    if rig::find().is_none() {
        return;
    }
    let _bus = BUS.lock().await;

    let run = download_under(&format!(
        r#"{{ "speed_limits_on": true, "speed_limit_kb": {CAP_KB} }}"#
    ))
    .await;

    let expected = Duration::from_secs_f64(FILE_SIZE as f64 / CAP_BYTES as f64);
    assert!(
        run.took > SLOW,
        "2.4 MB through a {CAP_BYTES} B/s cap took {:?}; at that speed it is \
         {expected:?} of work, so the cap did nothing",
        run.took
    );

    // The other half, and the one that could quietly be faked: the rate on the
    // bus is a measurement by `rate::Meter` of bytes that actually arrived, and
    // it has to land near the cap without ever being *derived* from it.
    let measured: Vec<u64> = run.rates.iter().copied().filter(|r| *r > 0).collect();
    assert!(
        !measured.is_empty(),
        "a six-second transfer reported no speed at any point ({} samples, all zero)",
        run.rates.len()
    );
    let fastest = measured.iter().copied().max().expect("a measured rate");
    // A band, not a number. Pacing works in whole 64 KiB chunks and the meter
    // averages over five seconds, so anything tighter would be asserting the
    // fixture's jitter — but a transfer running at four times its cap is not a
    // transfer that is being paced.
    assert!(
        (CAP_BYTES / 4..CAP_BYTES * 2).contains(&fastest),
        "reported {fastest} B/s under a {CAP_BYTES} B/s cap. All samples: {measured:?}"
    );
}

/// The combination rule, where it actually costs something to get wrong: a host
/// listed with a zero runs flat out while the global cap still stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_of_its_own_beats_the_global_cap() {
    if rig::find().is_none() {
        return;
    }
    let _bus = BUS.lock().await;

    let run = download_under(&format!(
        r#"{{ "speed_limits_on": true,
              "speed_limit_kb": {CAP_KB},
              "host_speed_limit_kb": {{ "rig": 0 }} }}"#
    ))
    .await;

    assert!(
        run.took < SLOW,
        "the host's own \"no limit\" did not lift the global cap: {:?} for a \
         transfer that takes well under a second unpaced",
        run.took
    );
}

/// And the switch, which is the control people actually reach for: the numbers
/// stay in the file and nothing is capped.
#[tokio::test(flavor = "multi_thread")]
async fn the_switch_lifts_every_cap_without_touching_the_numbers() {
    if rig::find().is_none() {
        return;
    }
    let _bus = BUS.lock().await;

    let run = download_under(&format!(
        r#"{{ "speed_limits_on": false,
              "speed_limit_kb": {CAP_KB},
              "host_speed_limit_kb": {{ "rig": 1 }} }}"#
    ))
    .await;

    assert!(
        run.took < SLOW,
        "the switch is off and this transfer was still paced ({:?}) — with a \
         1 KiB/s host cap in the file it would have taken most of an hour",
        run.took
    );
}

/// The failure mode a speed limit invites, and the reason the pacing sleep is
/// sliced: a transfer that is waiting must still let go when it is told to.
///
/// Capped at 8 KiB/s a 64 KiB chunk is followed by eight seconds of doing
/// nothing. Slept in one piece — or slept without telling tokio, on a machine
/// with one worker thread — those eight seconds are a daemon that has stopped
/// listening: the reporter cannot run to notice the pause, and the next job
/// cannot start. So the thing asserted is not the pause itself (which is a state
/// change and would pass either way) but that the *engine* comes back: a second
/// job enqueued straight afterwards has to run.
#[tokio::test(flavor = "multi_thread")]
async fn a_paced_transfer_still_lets_go_when_it_is_paused() {
    let Some(rig) = rig::find() else { return };
    let _bus = BUS.lock().await;

    /// One chunk of the transport's 64 KiB costs eight seconds at this cap.
    const CRAWL_KB: u64 = 8;
    /// Comfortably inside those eight seconds, comfortably outside the quarter
    /// second the reporter takes to notice plus the 25 ms a slice can cost.
    const LET_GO: Duration = Duration::from_secs(4);

    let dir = tempfile::tempdir().expect("create test dir");
    let ssh_config = rig
        .ssh_config_via(RIG_PORT, dir.path())
        .expect("write ssh_config");
    let mut daemon = Daemon::spawn(
        &ssh_config,
        &format!(r#"{{ "speed_limits_on": true, "speed_limit_kb": {CRAWL_KB} }}"#),
    );
    let proxy = client(&mut daemon).await;

    let big = proxy
        .enqueue(
            "download",
            "rig",
            &dir.path().join("app.js").to_string_lossy(),
            &rig.sandbox_path("app.js"),
        )
        .await
        .expect("enqueue the slow download");

    // Wait until it is genuinely inside the transfer — bytes have moved, so the
    // next thing it is doing is sitting out a pacing wait.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            Instant::now() < deadline,
            "the capped download never started moving — daemon log:\n{}",
            daemon.log()
        );
        let jobs = proxy.list().await.expect("list jobs");
        let job = jobs.iter().find(|j| j.id == big).expect("job is listed");
        if job.state == "running" && job.bytes_done > 0 {
            break;
        }
        tokio::time::sleep(POLL).await;
    }

    proxy.pause(big).await.expect("pause the slow download");

    // The prod: a file small enough to be one chunk, which the pacing never
    // charges for. If it finishes, the engine got out of the wait, moved on, and
    // is still answering — all three of the things a whole-second blocking sleep
    // would have taken away.
    let asked = Instant::now();
    let small = proxy
        .enqueue(
            "download",
            "rig",
            &dir.path().join("index.html").to_string_lossy(),
            &rig.sandbox_path("index.html"),
        )
        .await
        .expect("enqueue the small download");

    let deadline = asked + LET_GO;
    loop {
        assert!(
            Instant::now() < deadline,
            "a job enqueued behind a paced transfer did not run within {LET_GO:?} — \
             the pacing sleep is holding the engine, and a cancel would be held \
             the same way. Daemon log:\n{}",
            daemon.log()
        );
        let jobs = proxy.list().await.expect("list jobs");
        if jobs.iter().any(|j| j.id == small && j.state == "done") {
            break;
        }
        tokio::time::sleep(POLL).await;
    }
    assert_eq!(
        fs::metadata(dir.path().join("index.html"))
            .expect("the second download landed")
            .len(),
        4096
    );
}
