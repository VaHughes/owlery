// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration tests against the local FTP rig (`spike/rig/setup.sh`): a
//! pyftpdlib server in a venv under the rig, serving `spike/rig/sandbox` on
//! 127.0.0.1:2121 in the clear and 127.0.0.1:2122 under explicit FTPS.
//!
//! Same skip policy as `tests/rig.rs`, deliberately identical rather than
//! merely similar: every test here SKIPS (passes, with an eprintln naming the
//! command to run) when the rig is down, because a red CI nobody can fix from
//! CI trains people to ignore red.
//!
//! **What a green run with the rig down does not tell you.** The unit tests in
//! `src/ftp.rs` cover the plaintext gate, the MLSD parser and the calendar; not
//! one byte of FTP is spoken without the rig. The FTP arm is only
//! proven when this file has actually run — a legacy protocol proved against a
//! mock is a legacy protocol nobody has spoken.
//!
//! The tests use the FTPS port wherever the thing under test is not the
//! encryption itself, because that is the configuration we want people on.
//! `plain_ftp_still_works` is the one that keeps the other arm honest.

use owlery_transport::{Entry, Ftp, FtpTarget, PlaintextWarning, Transport, TransportError};
use std::net::TcpStream;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

/// Port of the plain-FTP rig, and of the FTPS one. Both are set in setup.sh.
const PLAIN_PORT: u16 = 2121;
const TLS_PORT: u16 = 2122;
const USER: &str = "owlery";
const PASSWORD: &str = "owlery";

/// The FTP server is rooted at `spike/rig/sandbox`, so everything the tests
/// touch is under `/ftp` — its own subtree, because `tests/rig.rs` asserts the
/// exact contents of the SFTP sandbox and the two suites must not write into
/// each other's assertions.
const ROOT: &str = "/ftp";

struct Rig {
    /// The self-signed certificate the FTPS server presents, pinned per target
    /// rather than trusted machine-wide.
    certificate: PathBuf,
}

/// `None` (with a reason on stderr) when the rig is not up.
///
/// Two cheap facts — the generated certificate exists and something is
/// listening — probed once per binary rather than once per test, for the reason
/// `tests/rig.rs` records: a per-test probe is a connect-then-disconnect, which
/// is what a server's anti-abuse machinery is built to punish.
fn rig() -> Option<Rig> {
    let rig_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spike/rig");
    let certificate = rig_dir.join("ftps.crt");
    if !certificate.exists() || !rig_dir.join("sandbox/ftp").is_dir() {
        eprintln!("SKIP: ftp rig not set up — run ./spike/rig/setup.sh");
        return None;
    }
    static LISTENING: OnceLock<bool> = OnceLock::new();
    if !*LISTENING.get_or_init(|| {
        [PLAIN_PORT, TLS_PORT].iter().all(|port| {
            let addr = format!("127.0.0.1:{port}").parse().expect("static addr");
            TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
        })
    }) {
        eprintln!(
            "SKIP: nothing listening on 127.0.0.1:{PLAIN_PORT}/{TLS_PORT} — \
             run ./spike/rig/setup.sh"
        );
        return None;
    }
    Some(Rig { certificate })
}

/// Connect over FTPS, through the boxed trait object on purpose: these tests
/// double as proof that the daemon's `Box<dyn Transport>` pattern works for
/// this arm and not merely that it compiles.
async fn ftps(rig: &Rig) -> Box<dyn Transport> {
    let target =
        FtpTarget::ftps("127.0.0.1", TLS_PORT, USER, PASSWORD).trusting(rig.certificate.clone());
    let mut t = Ftp::connect(&target).await.expect("connect over ftps");
    // Under Cargo's scratch directory, not the developer's state directory.
    t.set_resume_dir(std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("resume-ftp"));
    Box::new(t)
}

/// A unique path under `/ftp/uploads`, so tests running in parallel cannot
/// collide and a failure leaves evidence naming the test that produced it.
fn scratch(label: &str) -> String {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_nanos();
    format!("{ROOT}/uploads/{label}-{unique}")
}

fn named<'a>(entries: &'a [Entry], name: &str) -> &'a Entry {
    entries
        .iter()
        .find(|e| e.name == name)
        .unwrap_or_else(|| panic!("{name} listed"))
}

/// A progress callback that never asks to stop.
fn onwards(_: u64) -> ControlFlow<()> {
    ControlFlow::Continue(())
}

#[tokio::test]
async fn ftps_lists_the_sandbox_with_real_dates() {
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;

    let entries = t.list_dir(ROOT).await.expect("list the ftp sandbox");
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    // Directories first, then names, dotfile included — the same
    // `listing_order` the panes use, and the same rule that hiding dotfiles is
    // a UI toggle and not a transport policy. Exact on purpose: it is what
    // catches an entry being dropped or an order being re-derived. Nothing else
    // may write into this directory; anything that needs to uses `uploads/`.
    assert_eq!(names, ["assets", "uploads", ".env", "app.js", "index.html"]);

    let app_js = named(&entries, "app.js");
    assert!(!app_js.is_dir);
    // setup.sh writes exactly 2_400_000 bytes. A wrong number here means we are
    // misreading MLSD's `size` fact, which is the bug a size column would ship.
    assert_eq!(app_js.len, 2_400_000);
    assert_ne!(
        app_js.mode.expect("MLSD carries UNIX.mode") & 0o400,
        0,
        "owner-readable"
    );

    // The point of preferring MLSD: a date we were actually told, not one
    // inferred from an `ls` line with no year on it. Bounded rather than
    // compared to a constant, because the fixture is written by setup.sh
    // whenever it last ran.
    let modified = app_js.modified.expect("MLSD carries a modify fact");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs() as i64;
    assert!(
        modified > 1_700_000_000 && modified <= now + 60,
        "a plausible mtime, got {modified}"
    );

    assert!(named(&entries, "assets").is_dir);

    t.close().await.expect("clean close");
}

#[tokio::test]
async fn plain_ftp_still_works_once_the_warning_has_been_built() {
    let Some(rig) = rig() else { return };
    // The whole plaintext path, end to end: the only way to reach this
    // constructor is through a warning naming the host, and the connection it
    // produces then has to actually work. A gate that made the insecure arm
    // unusable rather than deliberate would be a different bug.
    let warning = PlaintextWarning::for_host("127.0.0.1");
    let target = FtpTarget::plaintext(warning, PLAIN_PORT, USER, PASSWORD);
    assert!(target.warning().is_some(), "the target carries the warning");

    let mut t: Box<dyn Transport> =
        Box::new(Ftp::connect(&target).await.expect("connect in the clear"));
    // The arm says which it is, in a word a log can be grepped for.
    assert!(t.describe().contains("no encryption"), "{}", t.describe());

    let entries = t.list_dir(ROOT).await.expect("list over plain ftp");
    assert_eq!(named(&entries, "index.html").len, 4096);

    t.close().await.expect("clean close");

    // ...and the encrypted arm says the opposite, so the two cannot be confused
    // in a log line.
    let s = ftps(&rig).await;
    assert!(s.describe().contains("ftps"), "{}", s.describe());
    s.close().await.expect("clean close");
}

#[tokio::test]
async fn an_upload_round_trips_through_a_part_file() {
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;
    let dir = tempfile::tempdir().expect("tempdir");

    let source = dir.path().join("report.txt");
    let body = "the quick brown fox\n".repeat(5000);
    tokio::fs::write(&source, &body)
        .await
        .expect("write source");

    let remote = scratch("roundtrip");
    let up = t
        .upload(&source, &remote, &mut onwards)
        .await
        .expect("upload");
    assert_eq!(up.total, body.len() as u64);
    assert_eq!(up.resumed_from, 0);

    // The server agrees about the size, which is the check `upload` makes
    // before it commits — asserted here too so a change that dropped it fails
    // something.
    assert_eq!(t.size_of(&remote).await.expect("size"), body.len() as u64);
    assert!(t
        .matches_file(
            &remote,
            std::fs::File::open(&source).unwrap(),
            up.total,
            &mut onwards,
        )
        .await
        .unwrap()
        .is_some());
    assert!(t.reusable());

    let back = dir.path().join("report-back.txt");
    let down = t
        .download(&remote, &back, &mut onwards)
        .await
        .expect("download");
    assert_eq!(down.total, body.len() as u64);
    assert_eq!(
        tokio::fs::read_to_string(&back).await.expect("read back"),
        body
    );
    // Nothing is left behind under the staging name, on either side.
    assert!(!back.with_extension("txt.filepart").exists());

    t.remove_file(&remote).await.expect("tidy up");
    t.close().await.expect("clean close");
}

#[tokio::test]
async fn a_dropped_ftps_download_retires_the_session_with_its_pending_reply() {
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("snapshot");
    let remote = format!("{ROOT}/app.js");
    let arrived = tokio::sync::Notify::new();
    let mut progress = |_| {
        arrived.notify_one();
        ControlFlow::Continue(())
    };
    tokio::select! {
        biased;
        _ = arrived.notified() => {}
        result = t.download(&remote, &local, &mut progress) => panic!("expected an in-flight download: {result:?}"),
    }
    assert!(!t.reusable());
    assert!(t.size_of(&remote).await.is_err());
    assert!(!local.exists());
}

#[tokio::test]
async fn a_partial_ftps_comparison_retires_the_session_with_its_unread_reply() {
    let Some(rig) = rig() else { return };
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("test");
    let path = format!("{ROOT}/app.js");
    let mut t = ftps(&rig).await;
    t.download(&path, &local, &mut onwards).await.unwrap();
    let mut bytes = std::fs::read(&local).unwrap();
    let length = bytes.len() as u64;
    let open = || std::fs::File::open(&local).unwrap();
    let result = t
        .matches_file(&path, open(), length, &mut |_| ControlFlow::Break(()))
        .await;
    assert!(matches!(result, Err(TransportError::Interrupted { .. })));
    assert!(!t.reusable());
    let _ = t.close().await;

    let mut t = ftps(&rig).await;
    bytes[0] ^= 1;
    std::fs::write(&local, bytes).unwrap();
    assert!(t
        .matches_file(&path, open(), length, &mut onwards)
        .await
        .unwrap()
        .is_none());
    assert!(!t.reusable());
    let _ = t.close().await;
}

#[tokio::test]
async fn a_download_resumes_from_what_is_already_there() {
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;
    let dir = tempfile::tempdir().expect("tempdir");

    // Stop part-way, then start again and check the second attempt did not
    // re-fetch the first half. This is the whole reason `REST` is asked about
    // in FEAT: on a server without it, the resume would be a silently corrupt
    // file, and the transport restarts instead.
    let remote = format!("{ROOT}/app.js");
    let local = dir.path().join("app.js");
    let part = dir.path().join("app.js.filepart");

    let mut stop_after = |done: u64| {
        if done >= 512 * 1024 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let stopped = t.download(&remote, &local, &mut stop_after).await;
    match stopped {
        Err(TransportError::Interrupted { bytes_done, .. }) => {
            assert!(bytes_done >= 512 * 1024, "{bytes_done}");
        }
        other => panic!("expected an interruption, got {other:?}"),
    }
    // Interrupted is a decision, not a failure: what arrived is kept, under the
    // staging name, and the destination is untouched.
    assert!(part.exists(), "the part file is the resume point");
    assert!(!local.exists(), "nothing is committed part-way");
    let kept = tokio::fs::metadata(&part).await.expect("part").len();

    // The session survives the abort. The daemon reuses one session across
    // jobs, so a cancelled transfer that left the control channel out of step
    // would break the *next* job rather than this one.
    let entries = t.list_dir(ROOT).await.expect("the session still works");
    assert_eq!(named(&entries, "app.js").len, 2_400_000);

    let finished = t
        .download(&remote, &local, &mut onwards)
        .await
        .expect("resume");
    assert_eq!(finished.total, 2_400_000);
    assert_eq!(
        finished.resumed_from, kept,
        "the second attempt carried on rather than starting again"
    );
    assert_eq!(
        tokio::fs::metadata(&local).await.expect("local").len(),
        2_400_000
    );
    assert!(!part.exists(), "the staging file is gone once it commits");

    t.close().await.expect("clean close");
}

#[tokio::test]
async fn a_part_longer_than_the_file_is_not_committed_as_the_file() {
    // Invariant 15: a part left by a different, larger file used to be clamped
    // to this file's size and committed as a verified download.
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let local = dir.path().join("app.js");
    std::fs::write(dir.path().join("app.js.filepart"), vec![b'q'; 2_500_000]).unwrap();
    let out = t
        .download(&format!("{ROOT}/app.js"), &local, &mut onwards)
        .await
        .expect("download");
    assert_eq!(out.resumed_from, 0);
    let body = std::fs::read(&local).unwrap();
    assert_eq!(body.len(), 2_400_000);
    assert!(!body.contains(&b'q'), "none of the other file's bytes");
    t.close().await.expect("clean close");
}

#[tokio::test]
async fn an_interrupted_upload_leaves_a_resume_point() {
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;
    let dir = tempfile::tempdir().expect("tempdir");

    let source = dir.path().join("big.bin");
    tokio::fs::write(&source, vec![7u8; 900_000])
        .await
        .expect("write source");
    let remote = scratch("resume-up");
    let part = format!("{remote}.filepart");

    let mut stop_after = |done: u64| {
        if done >= 256 * 1024 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    match t.upload(&source, &remote, &mut stop_after).await {
        Err(TransportError::Interrupted { bytes_done, .. }) => {
            assert!(bytes_done >= 256 * 1024, "{bytes_done}");
        }
        other => panic!("expected an interruption, got {other:?}"),
    }
    // Closing the data connection is what commits what was sent, so an
    // interrupted upload has to have left something behind — otherwise "pause"
    // would silently mean "start again".
    let staged = t
        .size_of(&part)
        .await
        .expect("the part file is on the server");
    assert!(staged >= 256 * 1024, "{staged}");
    assert!(
        t.size_of(&remote).await.is_err(),
        "nothing is committed part-way"
    );

    let finished = t
        .upload(&source, &remote, &mut onwards)
        .await
        .expect("resume");
    assert_eq!(finished.total, 900_000);
    assert_eq!(finished.resumed_from, staged, "APPE carried on from there");
    assert_eq!(t.size_of(&remote).await.expect("size"), 900_000);

    t.remove_file(&remote).await.expect("tidy up");
    t.close().await.expect("clean close");
}

#[tokio::test]
async fn rename_refuses_a_destination_that_is_already_taken() {
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("one.txt");
    tokio::fs::write(&source, b"one").await.expect("write");

    let a = scratch("rename-a");
    let b = scratch("rename-b");
    t.upload(&source, &a, &mut onwards).await.expect("upload a");
    t.upload(&source, &b, &mut onwards).await.expect("upload b");

    // The safety property: `RNFR`/`RNTO` is a silent replace on most servers,
    // exactly like SFTP's posix-rename, so the transport asks first and answers
    // with a *typed* refusal the UI can turn into a choice.
    match t.rename(&a, &b).await {
        Err(TransportError::Exists { path }) => assert_eq!(path, b),
        other => panic!("expected a refusal, got {other:?}"),
    }
    // ...and nothing moved.
    assert!(t.size_of(&a).await.is_ok(), "the source is still there");
    assert!(t.size_of(&b).await.is_ok(), "the destination is untouched");

    // A free destination still renames.
    let c = scratch("rename-c");
    t.rename(&a, &c).await.expect("rename to a free name");
    assert!(t.size_of(&a).await.is_err());
    assert!(t.size_of(&c).await.is_ok());

    t.remove_file(&b).await.expect("tidy up");
    t.remove_file(&c).await.expect("tidy up");
    t.close().await.expect("clean close");
}

#[tokio::test]
async fn remove_dir_refuses_a_directory_that_is_not_empty() {
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("x.txt");
    tokio::fs::write(&source, b"x").await.expect("write");

    // Nested, so `create_dir` is doing the "make the parents too" walk that FTP
    // has no single command for.
    let base = scratch("rmdir");
    let deep = format!("{base}/inner");
    t.create_dir(&deep).await.expect("create parents and child");
    // Twice: already-there is success, or a transfer of three files into one
    // new folder fails on the second.
    t.create_dir(&deep).await.expect("idempotent");

    let file = format!("{deep}/x.txt");
    t.upload(&source, &file, &mut onwards)
        .await
        .expect("upload");

    // Invariant 8: there is no recursive delete anywhere, and the guard is that
    // removing a directory with something in it fails *loudly* rather than
    // taking the contents with it. Over SFTP the server enforces that; RFC 959
    // never promised it, so the transport checks.
    let refused = t.remove_dir(&base).await.expect_err("must refuse");
    assert!(
        matches!(&refused, TransportError::Remove { path, .. } if path == &base),
        "{refused:?}"
    );
    // The sentence a person sees hedges in words about folders rather than
    // claiming a type we could not always justify.
    let said = owlery_transport::plain(&refused);
    assert!(said.contains("would not delete"), "{said}");
    assert!(
        t.size_of(&file).await.is_ok(),
        "the contents are still there"
    );

    // Deepest first, which is the plan `delete_plan` produces.
    t.remove_file(&file).await.expect("remove the file");
    t.remove_dir(&deep).await.expect("remove the inner dir");
    t.remove_dir(&base).await.expect("remove the outer dir");
    assert!(t.list_dir(&base).await.is_err(), "and it is gone");

    t.close().await.expect("clean close");
}

#[tokio::test]
async fn realpath_resolves_a_directory_and_leaves_the_session_where_it_was() {
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;

    // FTP has no REALPATH; this is CWD + PWD, so unlike the SFTP arm it only
    // answers for directories — and, unlike the SFTP arm, success does prove
    // the directory is there.
    assert_eq!(t.realpath(".").await.expect("the login directory"), "/");
    assert_eq!(t.realpath(ROOT).await.expect("an absolute path"), ROOT);

    // A file has no answer, and neither does something that is not there. Both
    // are errors rather than a plausible-looking string.
    assert!(t.realpath(&format!("{ROOT}/app.js")).await.is_err());
    assert!(t.realpath(&format!("{ROOT}/nowhere")).await.is_err());

    // The probe walks into the directory to ask, so the thing that would break
    // silently is it not walking back out. Every later relative path depends on
    // this.
    assert_eq!(t.realpath(".").await.expect("still at the top"), "/");

    t.close().await.expect("clean close");
}

#[tokio::test]
async fn a_refusal_reaches_the_user_as_a_sentence_and_not_as_a_reply_code() {
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;

    // The regression `plain()` exists to prevent, in this arm: whatever the
    // server says, what reaches a person must be a sentence with no protocol
    // debris in it.
    let e = t
        .list_dir(&format!("{ROOT}/not-a-directory"))
        .await
        .expect_err("no such directory");
    let said = owlery_transport::plain(&e);
    for leak in ["550", "Invalid response", "FtpError", "Status"] {
        assert!(!said.contains(leak), "{leak:?} leaked into: {said}");
    }
    assert!(said.ends_with('.'), "{said}");
    assert!(
        said.chars().next().is_some_and(char::is_uppercase),
        "{said}"
    );
    // ...while the log still gets the whole chain, including the code.
    assert!(
        owlery_transport::describe(&e).len() > said.len() / 2,
        "the cause is not thrown away"
    );

    t.close().await.expect("clean close");
}

#[tokio::test]
async fn a_wrong_password_fails_to_connect_rather_than_half_connecting() {
    let Some(rig) = rig() else { return };
    let target = FtpTarget::ftps("127.0.0.1", TLS_PORT, USER, "not-the-password")
        .trusting(rig.certificate.clone());
    match Ftp::connect(&target).await {
        Err(TransportError::Connect { host, .. }) => assert_eq!(host, "127.0.0.1"),
        other => panic!("expected a connect failure, got {other:?}"),
    }
}

#[tokio::test]
async fn an_unpinned_self_signed_certificate_is_not_trusted() {
    let Some(_rig) = rig() else { return };
    // The rig's certificate is self-signed and is not in the system store, so
    // *not* pinning it must fail. This is the test that would catch someone
    // reaching for `danger_accept_invalid_certs` to make the suite green: if
    // verification were ever turned off, this test would start passing the
    // connection and failing the assertion.
    let target = FtpTarget::ftps("127.0.0.1", TLS_PORT, USER, PASSWORD);
    let e = Ftp::connect(&target)
        .await
        .expect_err("an untrusted certificate must not connect");
    assert!(matches!(e, TransportError::Connect { .. }), "{e:?}");
}

#[tokio::test]
async fn staging_links_cannot_redirect_a_download() {
    let Some(rig) = rig() else { return };
    let mut t = ftps(&rig).await;
    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("unrelated");
    let dst = dir.path().join("copy");
    let part = dir.path().join("copy.filepart");
    std::fs::write(&victim, b"").unwrap();
    std::os::unix::fs::symlink(&victim, &part).unwrap();
    let attempt = t
        .download(&format!("{ROOT}/app.js"), &dst, &mut onwards)
        .await;
    assert_eq!(std::fs::metadata(&victim).unwrap().len(), 0);
    assert!(attempt.is_err() && !dst.exists() && part.is_symlink());
    t.close().await.unwrap();
}
