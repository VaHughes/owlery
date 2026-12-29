// SPDX-License-Identifier: GPL-3.0-or-later

//! What happens when the connection dies part-way through a transfer.
//!
//! This is the claim the whole product rests on:
//! an app that drops a 20,000-file transfer once has already lost, however good
//! it looks. Proving it needs a connection that can be broken on purpose, which
//! is what `owlery_testkit::chaos` is for.

use owlery_testkit::chaos::Chaos;
use owlery_testkit::rig;
use owlery_transport::{SystemSsh, Target, Transport, TransportError};
use std::ops::ControlFlow;
use std::path::Path;

/// The rig's app.js. Big enough on loopback that a cut lands mid-file.
const APP_JS_LEN: u64 = 2_400_000;
const CUT_AFTER: u64 = 700_000;

fn target(config: &Path) -> Target {
    Target {
        host: "rig".into(),
        config_file: Some(config.to_path_buf()),
    }
}

/// Resume records for this test binary, under Cargo's scratch directory rather
/// than the developer's real `$XDG_STATE_HOME`. Shared by every connection in
/// the binary, because a retry on a new connection must find what the first
/// attempt recorded, as the daemon's would.
fn ledgered(mut t: SystemSsh) -> SystemSsh {
    t.set_resume_dir(std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("resume-ssh"));
    t
}

#[tokio::test]
async fn a_cut_connection_leaves_a_resumable_filepart_and_commits_nothing() {
    let Some(r) = rig::find() else { return };
    let tmp = tempfile::tempdir().unwrap();

    let chaos = Chaos::start(format!("127.0.0.1:{}", rig::RIG_PORT).parse().unwrap())
        .await
        .expect("chaos proxy");
    let config = r.ssh_config_via(chaos.addr().port(), tmp.path()).unwrap();

    // Trigger on bytes rather than a timer: on loopback this file finishes in
    // milliseconds, so any sleep either fires before the transfer starts or after
    // it has already finished.
    chaos.cut_after_downstream_bytes(CUT_AFTER);

    let local = tmp.path().join("app.js");
    let part = tmp.path().join("app.js.filepart");

    let mut t = Box::new(ledgered(
        SystemSsh::connect(&target(&config)).await.expect("connect"),
    )) as Box<dyn Transport>;
    let err = t
        .download(&r.sandbox_path("app.js"), &local, &mut |_| {
            ControlFlow::Continue(())
        })
        .await
        .expect_err("the connection was cut, so this must fail");

    // A cut is a Transfer failure, never Verify: we never got far enough to
    // compare sizes, and Verify would wrongly suggest the data arrived corrupt.
    assert!(
        matches!(err, TransportError::Transfer { .. }),
        "expected a transfer error, got {err:?}"
    );
    assert!(chaos.was_cut(), "the proxy should have done the cutting");

    // The destination is untouched — this is the "never commit a partial file"
    // rule holding under the failure it exists for.
    assert!(
        !local.exists(),
        "a partial file must never appear at the real path"
    );

    // ...but the work so far is kept, which is what makes the retry cheap.
    let staged = std::fs::metadata(&part)
        .expect(".filepart should remain")
        .len();
    assert!(
        staged > 0 && staged < APP_JS_LEN,
        "expected a genuinely partial file, got {staged} of {APP_JS_LEN}"
    );

    // close() on a dead session must return an error, not panic — see the note in
    // SystemSsh::close. This assertion is the regression test for that.
    let closed = t.close().await;
    assert!(
        closed.is_err(),
        "closing a cut session should report an error"
    );
}

#[tokio::test]
async fn the_retry_resumes_from_the_filepart_instead_of_starting_over() {
    let Some(r) = rig::find() else { return };
    let tmp = tempfile::tempdir().unwrap();

    let chaos = Chaos::start(format!("127.0.0.1:{}", rig::RIG_PORT).parse().unwrap())
        .await
        .expect("chaos proxy");
    let config = r.ssh_config_via(chaos.addr().port(), tmp.path()).unwrap();
    chaos.cut_after_downstream_bytes(CUT_AFTER);

    let local = tmp.path().join("app.js");
    let part = tmp.path().join("app.js.filepart");
    let remote = r.sandbox_path("app.js");

    // First attempt: dies part-way.
    let mut t = Box::new(ledgered(
        SystemSsh::connect(&target(&config)).await.expect("connect"),
    )) as Box<dyn Transport>;
    let _ = t
        .download(&remote, &local, &mut |_| ControlFlow::Continue(()))
        .await
        .expect_err("cut");
    let staged = std::fs::metadata(&part).unwrap().len();
    let _ = t.close().await;

    // The server comes back. Existing connections stay dead, which is what
    // recovery actually looks like.
    chaos.heal();

    let mut t = Box::new(ledgered(
        SystemSsh::connect(&target(&config))
            .await
            .expect("reconnect after the outage"),
    )) as Box<dyn Transport>;
    let mut first_report = None;
    let done = t
        .download(&remote, &local, &mut |n| {
            first_report.get_or_insert(n);
            ControlFlow::Continue(())
        })
        .await
        .expect("the retry should finish");

    // Three independent pieces of evidence that it resumed rather than restarted.
    //
    // 1. The transport says where it started from, and that matches exactly what
    //    the previous attempt had staged.
    assert_eq!(
        done.resumed_from, staged,
        "resume point should be whatever the .filepart already held"
    );
    // 2. The first progress report is already past the resume point — a restart
    //    would have begun near zero.
    assert!(
        first_report.unwrap_or(0) > staged,
        "first progress report {:?} should be beyond the resume point {staged}",
        first_report
    );
    // 3. The total bytes the server ever sent us, across both attempts, is well
    //    under two full copies. This is the evidence that does not depend on the
    //    transport's own bookkeeping being honest.
    assert!(
        chaos.downstream_bytes() < APP_JS_LEN * 2,
        "server sent {} bytes, which is about two whole copies — that is a restart",
        chaos.downstream_bytes()
    );

    assert_eq!(done.total, APP_JS_LEN);
    assert_eq!(std::fs::metadata(&local).unwrap().len(), APP_JS_LEN);
    assert!(
        !part.exists(),
        "the .filepart must be renamed away on success"
    );

    // The rig's app.js is all 'y'; a resume that spliced the two halves wrongly
    // would show up here as a length or content mismatch.
    let body = std::fs::read(&local).unwrap();
    assert!(
        body.iter().all(|b| *b == b'y'),
        "content is corrupt after resume"
    );

    let _ = t.close().await;
}
