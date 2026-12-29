// SPDX-License-Identifier: GPL-3.0-or-later

//! Recovery tests: the real daemon binary, the local SFTP rig, and a chaos proxy
//! in between that cuts the connection mid-transfer.
//!
//! This is the headline claim under test — a transfer that loses its connection
//! finishes anyway, and *resumes* rather than starting over. `e2e.rs` proves the
//! happy path; this file proves the promise that makes the daemon worth having.
//!
//! The harness (Drop-guarded daemon, serializing bus mutex, poll-don't-sleep,
//! skip when the rig is down) mirrors `e2e.rs`. It is duplicated rather than
//! shared because each integration-test binary compiles alone, and the pieces
//! differ where it matters: this daemon is pointed at a generated ssh_config
//! that routes through the proxy, not at the rig directly.

use owlery_daemon::service::JobView;
use owlery_daemon::BUS_NAME;
use owlery_testkit::bus::PrivateBus;
use owlery_testkit::chaos::Chaos;
use owlery_testkit::rig::{self, RIG_PORT};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// setup.sh writes exactly this many bytes into the rig's `app.js`.
const FILE_SIZE: u64 = 2_400_000;
/// Cut roughly a third of the way in: far enough that the transfer is genuinely
/// mid-file, far short enough that a resume has a large tail left to move — the
/// gap between the two is what the byte-accounting assertion measures.
const CUT_AT: u64 = 800_000;

/// The cut is detected by ssh either instantly (RST) or via its keepalive
/// (ServerAliveInterval 1, CountMax 2, so ~2-3s). 30s of slack blames a stuck
/// engine, not a busy laptop.
const FAIL_TIMEOUT: Duration = Duration::from_secs(30);
/// The retry has to wait out the engine's own backoff (2s for the first retry,
/// more if the timing races badly) and then move the remaining ~1.6 MB, so the
/// road to "done" gets a much longer leash than e2e's happy path.
const DONE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the daemon gets to claim its bus name after spawning.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

/// Serializes the tests. Each daemon has its own private bus, but they share
/// the rig, and the chaos proxy and speed-limit timings assume one at a time.
/// Tokio mutex so the guard can be held across `.await`s without poisoning —
/// one test's panic must not cascade into every test after it. (Cargo runs the
/// e2e binary and this one sequentially, so a per-binary static is enough.)
static BUS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Client-side view of `io.owlery.Queue1`, only the methods these tests call.
/// Typed rather than dynamic so a wire-format drift fails loudly at
/// deserialize time; the literals mirror `owlery_daemon::{BUS_NAME, OBJECT_PATH}`.
#[zbus::proxy(
    interface = "io.owlery.Queue1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Queue {
    fn enqueue(&self, direction: &str, host: &str, local: &str, remote: &str) -> zbus::Result<u64>;
    fn list(&self) -> zbus::Result<Vec<JobView>>;
}

/// The daemon under test, killed on drop.
///
/// The kill must happen on *every* exit path, including a failed assertion: a
/// leaked daemon keeps the bus name and wedges every later `cargo test` run
/// with a failure that looks like a daemon bug and is actually test hygiene.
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
    /// `ssh_config` is the proxy-routed config from `Rig::ssh_config_via`, so
    /// every connection this daemon makes goes through the chaos proxy.
    fn spawn(ssh_config: &Path) -> Self {
        let scratch = tempfile::tempdir().expect("create scratch dir");

        // A scratch HOME and XDG_STATE_HOME so the daemon can never touch the
        // developer's real SSH world or real queue.
        let home = scratch.path().join("home");
        fs::create_dir_all(&home).expect("create scratch home");

        // Both streams to one file: a pipe nobody drains could block the
        // daemon; a file cannot, and it is what the failure messages quote.
        let log = scratch.path().join("daemon.log");
        let out = fs::File::create(&log).expect("create daemon log");
        let err = out.try_clone().expect("clone log handle");

        let bus = PrivateBus::start().expect("start a private session bus");

        let child = Command::new(env!("CARGO_BIN_EXE_owlery-daemon"))
            .env("HOME", &home)
            // XDG_CONFIG_HOME as well: it is exported in a desktop session and wins
            // over HOME, so without it this daemon read the developer's real
            // settings (speed limit, snapshot ceiling) and the test asserted
            // something about whoever ran it.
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
        // SIGKILL rather than a polite shutdown: the queue file is scratch. The
        // private bus goes when the `bus` field drops, right after this.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Waits for the daemon to answer on the bus, then hands back the proxy.
/// Polls a real method rather than sleeping: only a successful call proves the
/// daemon connected, published, and claimed the name.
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

/// Polls `List` until the job's state matches `want`, then returns that view.
///
/// A plain state match is enough here even though "failed" is transient (the
/// engine requeues it after backoff): the failed window lasts at least the 2s
/// minimum backoff, and the poll is 100ms, so it cannot be slept through.
async fn wait_for_state(
    proxy: &QueueProxy<'_>,
    daemon: &Daemon,
    id: u64,
    want: &str,
    timeout: Duration,
) -> JobView {
    let deadline = Instant::now() + timeout;
    let mut last = String::from("<never listed>");
    while Instant::now() < deadline {
        let jobs = proxy.list().await.expect("list jobs");
        match jobs.into_iter().find(|j| j.id == id) {
            Some(job) if job.state == want => return job,
            Some(job) => last = format!("{} ({})", job.state, job.detail),
            None => panic!("job {id} vanished from the queue while waited on"),
        }
        tokio::time::sleep(POLL).await;
    }
    panic!(
        "job {id} never reached \"{want}\" within {timeout:?} (last seen: {last}) — \
         daemon log:\n{}",
        daemon.log()
    );
}

/// The attempt counter the daemon reports inside `detail` ("… (attempt N)").
fn attempts_in(detail: &str) -> Option<u32> {
    detail
        .rsplit_once("(attempt ")?
        .1
        .strip_suffix(')')?
        .parse()
        .ok()
}

/// The headline test: a download loses its connection a third of the way in,
/// the server "comes back", and the daemon's own retry carries the job to done
/// — by resuming the `.filepart`, not by starting over.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_cut_mid_transfer_recovers_by_resuming() {
    let Some(rig) = rig::find() else { return };
    let _bus = BUS.lock().await;

    // Everything the daemon does to the "network" goes through this proxy.
    let upstream = SocketAddr::from(([127, 0, 0, 1], RIG_PORT));
    let chaos = Chaos::start(upstream).await.expect("start chaos proxy");

    let dir = tempfile::tempdir().expect("create test dir");
    let ssh_config = rig
        .ssh_config_via(chaos.addr().port(), dir.path())
        .expect("write proxied ssh_config");

    let mut daemon = Daemon::spawn(&ssh_config);
    let proxy = client(&mut daemon).await;

    // Arm the cut before enqueueing, so there is no race between the transfer
    // starting and the trigger being set.
    chaos.cut_after_downstream_bytes(CUT_AT);

    let local = dir.path().join("app.js");
    let id = proxy
        .enqueue(
            "download",
            "rig",
            &local.to_string_lossy(),
            &rig.sandbox_path("app.js"),
        )
        .await
        .expect("enqueue download");

    // Phase 1: the cut lands and the job fails.
    let failed = wait_for_state(&proxy, &daemon, id, "failed", FAIL_TIMEOUT).await;
    assert!(
        chaos.was_cut(),
        "the job failed but the proxy never cut — some other failure"
    );

    // "It genuinely died mid-file": the proxy delivered at least CUT_AT bytes
    // before killing the sockets, and the `.filepart` — the ledger a resume
    // actually reads — holds some but not all of the file. `bytes_done` is the
    // wrong witness for the lower bound: it is copied from the transfer every
    // 250ms as a display value, and on loopback the cut can land before the
    // first copy, so it may legitimately still be 0 here.
    let downstream_at_failure = chaos.downstream_bytes();
    assert!(
        downstream_at_failure >= CUT_AT,
        "proxy cut after only {downstream_at_failure} downstream bytes"
    );
    assert!(
        failed.bytes_done < FILE_SIZE,
        "a job that failed cannot have moved the whole file"
    );
    let stage = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(owlery_daemon::engine::is_transfer_staging)
        })
        .expect("an interrupted download keeps a private staging directory");
    let part = stage.join("file.filepart");
    let part_at_failure = fs::metadata(&part)
        .expect("a mid-file failure must leave a .filepart to resume from")
        .len();
    assert!(
        part_at_failure > 0 && part_at_failure < FILE_SIZE,
        ".filepart is {part_at_failure} bytes — the transfer did not die mid-file"
    );
    assert!(
        !local.exists(),
        "nothing may be committed to the final path while the job is failed"
    );

    // Phase 2: the server "comes back". Nothing pokes the daemon — the
    // recovery from here on is entirely the engine's own retry.
    chaos.heal();
    let healed_at = Instant::now();
    let done = wait_for_state(&proxy, &daemon, id, "done", DONE_TIMEOUT).await;
    let recovery = healed_at.elapsed();

    // The resumption proof. Every payload byte the client receives crosses the
    // proxy, and `downstream_bytes` only ever grows. After the cut nothing
    // flows until heal(), so everything above `downstream_at_failure` is retry
    // traffic. A restart-from-zero would have to push all 2_400_000 payload
    // bytes (plus framing) through after the failure mark; a resume only moves
    // the missing tail (~1.6 MB plus a few percent of ssh/sftp overhead). So
    // "retry traffic < one full copy" is impossible for a restart and holds
    // with ~700 KB of margin for a resume — sound evidence, not a heuristic.
    let retry_bytes = chaos.downstream_bytes() - downstream_at_failure;
    assert!(
        retry_bytes > 0,
        "the job finished but no retry traffic crossed the proxy"
    );
    assert!(
        retry_bytes < FILE_SIZE,
        "retry moved {retry_bytes} bytes — at least a whole file, so it restarted \
         instead of resuming ({part_at_failure} bytes were already on disk)"
    );

    // And the resumed file must be *correct*, not merely complete: stitching a
    // tail onto a partial file is exactly where an off-by-one would corrupt.
    assert_eq!(
        done.bytes_done, FILE_SIZE,
        "done job must report the full size"
    );
    let got = fs::read(&local).expect("downloaded file exists");
    assert_eq!(got.len() as u64, FILE_SIZE);
    // The "remote" is a local path, so the source is directly readable.
    let want = fs::read(rig.sandbox_path("app.js")).expect("read rig source file");
    assert!(
        got == want,
        "resumed file differs from the source byte-for-byte"
    );
    assert!(
        !stage.exists(),
        "a done job must not leave its private stage behind"
    );

    eprintln!(
        "recovered in {recovery:.1?} after heal: {part_at_failure} bytes salvaged, \
         {retry_bytes} bytes of retry traffic"
    );
}

/// A cut that never heals must not turn into a silent forever-loop.
///
/// Scoped to "the attempt counter climbs across the engine's own retries"
/// rather than waiting for the full give-up: five attempts means sitting out
/// 2+4+8+16s of backoff under the serializing bus lock, ~35s of wall clock for
/// one assertion. Reaching attempt 3 exercises two complete
/// fail -> backoff -> requeue -> fail cycles, which is exactly the property
/// that once broke (attempts stored inside the Failed state were lost on every
/// requeue, so the count never passed 1 and a dead host was retried for ever —
/// see `Engine::fail`). With the count provably surviving the requeue, the
/// `attempts < MAX_ATTEMPTS` gate stops the loop at five.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_that_never_heals_keeps_counting_attempts_toward_the_cap() {
    let Some(rig) = rig::find() else { return };
    let _bus = BUS.lock().await;

    let upstream = SocketAddr::from(([127, 0, 0, 1], RIG_PORT));
    let chaos = Chaos::start(upstream).await.expect("start chaos proxy");

    let dir = tempfile::tempdir().expect("create test dir");
    let ssh_config = rig
        .ssh_config_via(chaos.addr().port(), dir.path())
        .expect("write proxied ssh_config");

    let mut daemon = Daemon::spawn(&ssh_config);
    let proxy = client(&mut daemon).await;

    chaos.cut_after_downstream_bytes(CUT_AT);
    // No heal() anywhere in this test: every retry meets a dead proxy.

    let local = dir.path().join("app.js");
    let id = proxy
        .enqueue(
            "download",
            "rig",
            &local.to_string_lossy(),
            &rig.sandbox_path("app.js"),
        )
        .await
        .expect("enqueue download");

    // Attempt 1 (~3s) + 2s backoff + fast refail + 4s backoff + fast refail
    // lands around 12s; 30s of slack keeps a loaded machine honest.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut seen = 0u32;
    while Instant::now() < deadline {
        let jobs = proxy.list().await.expect("list jobs");
        let job = jobs
            .into_iter()
            .find(|j| j.id == id)
            .expect("job stays listed while failing");
        if job.state == "failed" {
            let attempts = attempts_in(&job.detail).unwrap_or_else(|| {
                panic!(
                    "failed detail must carry the attempt count, got {:?}",
                    job.detail
                )
            });
            // Monotone: a retry that reset the counter is the forever-loop bug.
            assert!(
                attempts >= seen,
                "attempt count went backwards: {seen} then {attempts}"
            );
            // Every one of these is a failure the daemon is coming back to,
            // and it has to say so: a client summarising the run reads
            // `will_retry` as "not lost yet", and a daemon that reported these
            // as final would have the window announcing three failed transfers
            // while the engine was still working on them.
            assert!(
                job.will_retry,
                "attempt {attempts} of a job the engine is still retrying reported                  itself final — daemon log:\n{}",
                daemon.log()
            );
            seen = attempts;
            if seen >= 3 {
                break;
            }
        }
        tokio::time::sleep(POLL).await;
    }
    assert!(
        seen >= 3,
        "attempts only reached {seen} — the engine is not counting its retries \
         toward the give-up cap. Daemon log:\n{}",
        daemon.log()
    );
    assert!(!local.exists(), "an unhealed download must commit nothing");
}

/// Speed is a measurement, and this is the only place it can be measured
/// end to end.
///
/// The unit tests prove the arithmetic (`rate::Meter`) and the invariant that a
/// job which stops running stops having a speed (`queue`). What neither can
/// reach is the wiring in between — the engine's reporter sampling on its timer,
/// the queue holding the result, and `JobView` carrying it across the bus. That
/// path is four lines in a loop and it is the whole feature.
///
/// It needs the proxy's throttle to exist at all: the rig is on loopback, where
/// 2.4 MB arrives in a fraction of a second and the meter correctly refuses to
/// report a rate measured over less than 750 ms. Throttled to `THROTTLE` the
/// same file takes about four seconds, which is a transfer with a speed.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_transfer_reports_a_measured_speed_and_a_finished_one_does_not() {
    let Some(rig) = rig::find() else { return };
    let _bus = BUS.lock().await;

    /// Slow enough that the transfer lasts several seconds, fast enough that the
    /// test does not. `FILE_SIZE / THROTTLE` is about four seconds.
    const THROTTLE: u64 = 600_000;

    let upstream = SocketAddr::from(([127, 0, 0, 1], RIG_PORT));
    let chaos = Chaos::start(upstream).await.expect("start chaos proxy");
    chaos.throttle(THROTTLE);

    let dir = tempfile::tempdir().expect("create test dir");
    let ssh_config = rig
        .ssh_config_via(chaos.addr().port(), dir.path())
        .expect("write proxied ssh_config");

    let mut daemon = Daemon::spawn(&ssh_config);
    let proxy = client(&mut daemon).await;

    let local = dir.path().join("app.js");
    let id = proxy
        .enqueue(
            "download",
            "rig",
            &local.to_string_lossy(),
            &rig.sandbox_path("app.js"),
        )
        .await
        .expect("enqueue download");

    // Watch it go by. Every rate seen while the job is running is collected
    // rather than only the first, so the assertion can talk about what the
    // transfer actually reported instead of catching one lucky sample.
    let deadline = Instant::now() + DONE_TIMEOUT;
    let mut rates: Vec<u64> = Vec::new();
    let mut finished = None;
    while Instant::now() < deadline {
        let jobs = proxy.list().await.expect("list jobs");
        let job = jobs
            .into_iter()
            .find(|j| j.id == id)
            .expect("job stays listed until it is done");
        match job.state.as_str() {
            "running" => rates.push(job.bytes_per_second),
            "done" | "failed" => {
                finished = Some(job);
                break;
            }
            _ => {}
        }
        tokio::time::sleep(POLL).await;
    }

    let job = finished.unwrap_or_else(|| {
        panic!(
            "the throttled download never finished within {DONE_TIMEOUT:?} — daemon log:\n{}",
            daemon.log()
        )
    });
    assert_eq!(
        job.state,
        "done",
        "throttled download failed: {} — daemon log:\n{}",
        job.detail,
        daemon.log()
    );

    let measured: Vec<u64> = rates.iter().copied().filter(|r| *r > 0).collect();
    assert!(
        !measured.is_empty(),
        "a four-second transfer reported no speed at any point ({} samples, all zero) \
         — the reporter is not measuring, or the measurement is not reaching the bus. \
         Daemon log:\n{}",
        rates.len(),
        daemon.log()
    );

    // A band, not a number: this asserts the daemon is reporting a measurement
    // of this transfer rather than a plausible-looking constant, and nothing
    // more. The proxy paces in whole chunks and the SFTP framing is not free, so
    // anything tighter would be asserting the fixture's jitter.
    let fastest = measured.iter().copied().max().expect("a measured rate");
    assert!(
        (THROTTLE / 4..THROTTLE * 4).contains(&fastest),
        "reported {fastest} B/s through a {THROTTLE} B/s pipe — that is not a \
         measurement of this transfer. All samples: {measured:?}"
    );

    // And the other half of the promise: nothing is moving any more, so there is
    // no speed to report. A finished row still showing 8 MB/s is a row claiming
    // work is happening.
    assert_eq!(
        job.bytes_per_second, 0,
        "a finished job must report no speed"
    );
    assert_eq!(
        fs::metadata(&local).expect("downloaded file exists").len(),
        FILE_SIZE
    );
}
