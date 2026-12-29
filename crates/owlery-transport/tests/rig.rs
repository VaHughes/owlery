// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration tests against the local SFTP rig (`spike/rig/setup.sh`): a
//! user-space sshd on 127.0.0.1:2222 with its own keys and ssh_config, so
//! nothing here touches the developer's real SSH world.
//!
//! CI has no rig, so every test SKIPS (passes with an eprintln) when the rig is
//! down, rather than failing. That trade is deliberate: a red CI nobody can fix
//! from CI trains people to ignore red, which is worse than a test that only
//! runs on dev machines. The unit tests in `src/` are the always-on layer.

use owlery_transport::{SystemSsh, Target, Transport, TransportError};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

struct Rig {
    ssh_config: PathBuf,
    /// The rig sandbox as seen by the "remote" server — same machine, so it is
    /// a local path, canonicalized because sftp paths should not lean on the
    /// server resolving `..`.
    sandbox: String,
}

/// `None` (with a reason on stderr) when the rig is not up. Detection is two
/// cheap facts — the generated ssh_config exists and something is listening on
/// 2222 — rather than a full ssh probe, which would double every test's cost
/// just to re-learn what `connect` is about to tell us anyway.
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
    // Probe once for the whole test binary, not once per test.
    //
    // A bare TCP connect that closes without authenticating is precisely what
    // OpenSSH 9.8+'s PerSourcePenalties exists to punish. Doing it in every test
    // got the harness banned by its own fixture, and the failures looked like
    // transport bugs rather than a self-inflicted rate limit.
    static LISTENING: OnceLock<bool> = OnceLock::new();
    if !*LISTENING.get_or_init(|| {
        let addr = "127.0.0.1:2222".parse().expect("static addr");
        TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
    }) {
        eprintln!("SKIP: nothing listening on 127.0.0.1:2222 — run ./spike/rig/setup.sh");
        return None;
    }
    let sandbox = sandbox
        .canonicalize()
        .expect("sandbox exists, so it canonicalizes");
    Some(Rig {
        ssh_config,
        sandbox: sandbox.to_string_lossy().into_owned(),
    })
}

/// Connect through the boxed trait object on purpose: these tests double as
/// proof that the daemon's `Box<dyn Transport>` usage pattern actually works
/// end to end, not just that it compiles.
async fn connect(rig: &Rig, host: &str) -> Box<dyn Transport> {
    let target = Target {
        host: host.into(),
        config_file: Some(rig.ssh_config.clone()),
    };
    let t = SystemSsh::connect(&target)
        .await
        .unwrap_or_else(|e| panic!("connect to {host}: {e}"));
    Box::new(ledgered(t))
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
async fn sftp_preserves_link_identity_and_never_aliases_invalid_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    std::fs::create_dir(dir.path().join("folder")).unwrap();
    std::os::unix::fs::symlink("folder", dir.path().join("link")).unwrap();
    let entries = t.list_dir(root).await.unwrap();
    let link = entries.iter().find(|e| e.name == "link").unwrap();
    assert_eq!(link.mode.unwrap_or(0) & 0o170000, 0o120000, "{link:?}");
    std::fs::write(
        dir.path().join(std::ffi::OsStr::from_bytes(b"bad\xff")),
        b"invalid",
    )
    .unwrap();
    std::fs::write(dir.path().join("bad\u{fffd}"), b"valid").unwrap();
    let result = t.list_dir(root).await;
    assert!(result.is_err(), "ambiguous SFTP listing: {result:?}");
    t.close().await.unwrap();
}

#[tokio::test]
async fn direct_connection_lists_the_sandbox() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;

    let entries = t.list_dir(&rig.sandbox).await.expect("list sandbox");
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    // Directories first, then names — including the dotfile, which the
    // transport must NOT hide (that is a UI toggle).
    //
    // An exact assertion, kept exact deliberately: it is what catches an entry
    // being hidden or an order being re-derived. That means nothing else may
    // write into the sandbox *root* — anything that needs to put a file
    // somewhere uses `uploads/`.
    assert_eq!(names, ["assets", "uploads", ".env", "app.js", "index.html"]);

    let app_js = entries
        .iter()
        .find(|e| e.name == "app.js")
        .expect("app.js listed");
    assert!(!app_js.is_dir);
    // setup.sh writes exactly 2_400_000 bytes; a wrong length here would mean
    // we are misreading SFTP attributes, the bug a size column would ship.
    assert_eq!(app_js.len, 2_400_000);
    // The rig runs a plain sshd, so permissions are always present; owner-read
    // is the one bit no umask removes.
    let mode = app_js.mode.expect("sftp-server sends permissions");
    assert_ne!(mode & 0o400, 0, "owner-readable, got {mode:o}");

    assert!(
        entries
            .iter()
            .find(|e| e.name == "assets")
            .expect("assets listed")
            .is_dir
    );

    t.close().await.expect("clean close");
}

#[tokio::test]
async fn proxy_jump_alias_works() {
    let Some(rig) = rig() else { return };
    // spike-behind-jump reaches the same sshd through a ProxyJump hop. The
    // transport never sees the hop — proving ssh_config does the resolving is
    // the entire reason arm A won.
    let mut t = connect(&rig, "spike-behind-jump").await;
    let entries = t
        .list_dir(&rig.sandbox)
        .await
        .expect("list through the jump");
    assert!(entries.iter().any(|e| e.name == "index.html"));
    t.close().await.expect("clean close");
}

#[tokio::test]
async fn listing_a_missing_directory_is_a_listdir_error() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;

    let missing = format!("{}/no-such-directory", rig.sandbox);
    let err = t
        .list_dir(&missing)
        .await
        .expect_err("listing a missing dir must fail");
    // The variant, not just "an error": the UI branches on which step failed.
    match &err {
        TransportError::ListDir { path, .. } => assert_eq!(path, &missing),
        other => panic!("expected ListDir, got {other:?}"),
    }

    // The session must survive a failed listing — one bad path must not cost
    // the user their connection.
    let entries = t
        .list_dir(&rig.sandbox)
        .await
        .expect("session still usable");
    assert!(!entries.is_empty());
    t.close().await.expect("clean close");
}

// Multi-thread, as the daemon runs. On the default current-thread runtime
// this passed on openssh-sftp-client 0.15.8 even with the child race in
// `connect` removed; on a multi-thread one it hung for 60 s (upstream #190).
// A test of the hang has to run where the hang happens.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connecting_to_an_unknown_alias_is_a_connect_error() {
    let Some(rig) = rig() else { return };
    // An alias the rig config does not define: ssh itself fails, and that must
    // surface as Connect — the variant the host-key alarm path also rides on.
    let target = Target {
        host: "spike-no-such-alias".into(),
        config_file: Some(rig.ssh_config.clone()),
    };
    // Timed, and the timing is the point. `Sftp::new` waits for a protocol
    // greeting and does not notice that the process it is reading from has
    // exited, so before the child's exit was raced against the handshake this
    // call hung until the caller's own timeout — an unresolvable hostname, where
    // ssh prints one line and dies in milliseconds, left a daemon job stuck in
    // `running` for thirty seconds.
    let started = std::time::Instant::now();
    let err = SystemSsh::connect(&target)
        .await
        .expect_err("bogus alias must not connect");
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(20),
        "a host that cannot be resolved should fail fast, took {took:?}"
    );

    match &err {
        TransportError::Connect { host, .. } => assert_eq!(host, "spike-no-such-alias"),
        other => panic!("expected Connect, got {other:?}"),
    }
    // And it should carry ssh's own words, not just "could not connect". This is
    // the whole reason stderr is drained rather than discarded.
    let described = owlery_transport::describe(&err);
    assert!(
        described.to_lowercase().contains("resolve"),
        "the reason should be ssh's: {described}"
    );
}

// ---- transfers ---------------------------------------------------------
//
// The staging rule is the thing under test, not just "bytes arrived":
// A partial or zero-byte file can never appear
// at the destination under its real name. Each test therefore checks the
// `.filepart` is gone as well as that the content is right.

#[tokio::test]
async fn sftp_rechecks_the_path_after_reading_an_open_handle() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir_in(Path::new(&rig.sandbox).join("uploads")).unwrap();
    let remote = dir.path().join("watched");
    let other = dir.path().join("other");
    std::fs::write(&remote, vec![b'a'; 200_000]).unwrap();
    std::fs::write(&other, "a second writer").unwrap();
    let pinned = std::fs::File::open(&remote).unwrap();
    let mut moved = false;
    let matched = t
        .matches_file(remote.to_str().unwrap(), pinned, 200_000, &mut |n| {
            if n > 0 && !moved {
                std::fs::rename(&other, &remote).unwrap();
                moved = true;
            }
            std::ops::ControlFlow::Continue(())
        })
        .await
        .unwrap();
    assert!(moved);
    assert!(
        matched.is_none(),
        "the open file matched but the path was replaced"
    );
    t.close().await.unwrap();
}

#[tokio::test]
async fn download_writes_the_whole_file_and_leaves_no_part_behind() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("index.html");

    let mut seen: Vec<u64> = Vec::new();
    let out = t
        .download(
            &format!("{}/index.html", rig.sandbox),
            &local,
            &mut |done| {
                seen.push(done);
                std::ops::ControlFlow::Continue(())
            },
        )
        .await
        .expect("download");

    assert_eq!(out.resumed_from, 0, "fresh download should not resume");
    assert_eq!(out.total, 4096);
    let remote = format!("{}/index.html", rig.sandbox);
    let open = || std::fs::File::open(&local).unwrap();
    let mut proceed = |_| std::ops::ControlFlow::Continue(());
    assert!(t
        .matches_file(&remote, open(), out.total, &mut proceed)
        .await
        .unwrap()
        .is_some());
    let mut changed = std::fs::read(&local).unwrap();
    changed[0] ^= 1;
    std::fs::write(&local, changed).unwrap();
    assert!(t
        .matches_file(&remote, open(), out.total, &mut proceed)
        .await
        .unwrap()
        .is_none());
    assert_eq!(std::fs::metadata(&local).unwrap().len(), 4096);
    assert!(
        !local.with_extension("html.filepart").exists(),
        "the .filepart must be renamed away once the size is verified"
    );
    assert_eq!(
        seen.last().copied(),
        Some(4096),
        "progress ends at the total"
    );
    assert!(
        seen.windows(2).all(|w| w[0] <= w[1]),
        "progress never goes backwards"
    );
    t.close().await.unwrap();
}

#[tokio::test]
async fn download_resumes_from_an_existing_filepart() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("big.bin");
    // Several read chunks long, so an attempt can stop part-way.
    let remote = format!(
        "{}/uploads/resume-src-{}.bin",
        rig.sandbox,
        std::process::id()
    );
    std::fs::write(&remote, vec![b'x'; 300_000]).unwrap();

    // A previous attempt that stopped part-way. Made by a real attempt, not by
    // writing a file: the part is resumed only when the ledger records what it
    // is a part of, and only a transfer writes that record.
    let stopped = t
        .download(&remote, &local, &mut |n| {
            if n >= 64 * 1024 {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        })
        .await;
    assert!(
        matches!(stopped, Err(TransportError::Interrupted { .. })),
        "{stopped:?}"
    );
    let part = dir.path().join("big.bin.filepart");
    let kept = std::fs::metadata(&part).unwrap().len();
    assert!(kept > 0 && kept < 300_000, "{kept}");

    let out = t
        .download(
            &remote,
            &local,
            &mut |_| std::ops::ControlFlow::Continue(()),
        )
        .await
        .expect("download");

    assert_eq!(
        out.resumed_from, kept,
        "should have continued, not restarted"
    );
    assert_eq!(out.total, 300_000);
    let body = std::fs::read(&local).unwrap();
    // All 'x', so a resume is indistinguishable from a restart by content
    // alone: resumed_from is what proves it, and the length proves we did not
    // append a second full copy.
    assert_eq!(body.len(), 300_000);
    assert!(body.iter().all(|b| *b == b'x'));
    std::fs::remove_file(&remote).ok();
    t.close().await.unwrap();
}

// Invariant 15. The part file's length used to be the whole ledger, clamped to
// the source's size, and success was a count that started from that clamp.

#[tokio::test]
async fn a_part_longer_than_the_file_is_not_committed_as_the_file() {
    // Left by a cancelled download of a *different*, larger file to the same
    // name. The old code read nothing past the clamp, counted 4096, and
    // renamed 8000 bytes of 'y' into place as a verified download.
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("index.html");
    std::fs::write(dir.path().join("index.html.filepart"), vec![b'y'; 8000]).unwrap();

    let out = t
        .download(&format!("{}/index.html", rig.sandbox), &local, &mut |_| {
            std::ops::ControlFlow::Continue(())
        })
        .await
        .expect("download");
    assert_eq!(
        out.resumed_from, 0,
        "nothing of that part belongs to this file"
    );
    let body = std::fs::read(&local).unwrap();
    assert_eq!(body.len(), 4096);
    assert!(body.iter().all(|b| *b == b'x'), "only this file's bytes");
    t.close().await.unwrap();
}

#[tokio::test]
async fn a_part_of_some_other_file_is_not_spliced_onto_this_one() {
    // Shorter than the file this time, so the old clamp let it through, and
    // the result was 1000 bytes of the other file and the rest of this one.
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("index.html");
    std::fs::write(dir.path().join("index.html.filepart"), vec![b'z'; 1000]).unwrap();

    let out = t
        .download(&format!("{}/index.html", rig.sandbox), &local, &mut |_| {
            std::ops::ControlFlow::Continue(())
        })
        .await
        .expect("download");
    assert_eq!(out.resumed_from, 0);
    assert!(std::fs::read(&local).unwrap().iter().all(|b| *b == b'x'));
    t.close().await.unwrap();
}

#[tokio::test]
async fn an_upload_edited_while_paused_starts_again() {
    // Pause, edit the file (same size, different bytes), resume. The old code
    // appended the new tail to the old prefix and committed it, because the
    // size matched. As a move, it then deleted the only good copy.
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("draft.bin");
    std::fs::write(&local, vec![b'1'; 200_000]).unwrap();
    let remote = format!("{}/uploads/edited-{}.bin", rig.sandbox, std::process::id());

    let stopped = t
        .upload(&local, &remote, &mut |n| {
            if n >= 50_000 {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        })
        .await;
    assert!(
        matches!(stopped, Err(TransportError::Interrupted { .. })),
        "{stopped:?}"
    );
    assert!(Path::new(&format!("{remote}.filepart")).exists());

    std::fs::write(&local, vec![b'2'; 200_000]).unwrap();
    let out = t
        .upload(
            &local,
            &remote,
            &mut |_| std::ops::ControlFlow::Continue(()),
        )
        .await
        .expect("upload");
    assert_eq!(out.resumed_from, 0, "the part is of the earlier version");
    let landed = std::fs::read(&remote).unwrap();
    assert_eq!(landed.len(), 200_000);
    assert!(landed.iter().all(|b| *b == b'2'), "only the edited bytes");
    std::fs::remove_file(&remote).ok();
    t.close().await.unwrap();
}

#[tokio::test]
async fn an_unchanged_upload_still_resumes() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("steady.bin");
    std::fs::write(&local, vec![b'3'; 200_000]).unwrap();
    let remote = format!("{}/uploads/steady-{}.bin", rig.sandbox, std::process::id());
    let _ = t
        .upload(&local, &remote, &mut |n| {
            if n >= 50_000 {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        })
        .await;
    let staged = std::fs::metadata(format!("{remote}.filepart"))
        .unwrap()
        .len();
    let out = t
        .upload(
            &local,
            &remote,
            &mut |_| std::ops::ControlFlow::Continue(()),
        )
        .await
        .expect("upload");
    assert_eq!(out.resumed_from, staged);
    assert_eq!(std::fs::read(&remote).unwrap(), vec![b'3'; 200_000]);
    std::fs::remove_file(&remote).ok();
    t.close().await.unwrap();
}

#[tokio::test]
async fn upload_commits_only_after_the_size_matches() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("payload.bin");
    std::fs::write(&local, vec![b'z'; 5000]).unwrap();

    // Into `uploads/`, not the sandbox root. `direct_connection_lists_the_sandbox`
    // asserts the root's exact contents, tests in one binary run in parallel, and
    // a file appearing there mid-listing fails that assertion for a reason that
    // has nothing to do with the code — a flake that shows up perhaps one run in
    // twenty and looks like a transport bug every time.
    let remote = format!(
        "{}/uploads/uploaded-{}.bin",
        rig.sandbox,
        std::process::id()
    );
    let out = t
        .upload(
            &local,
            &remote,
            &mut |_| std::ops::ControlFlow::Continue(()),
        )
        .await
        .expect("upload");

    assert_eq!(out.total, 5000);
    assert_eq!(out.resumed_from, 0);
    assert_eq!(std::fs::metadata(&remote).unwrap().len(), 5000);
    assert!(
        !Path::new(&format!("{remote}.filepart")).exists(),
        "the remote .filepart must be renamed away, not left beside the file"
    );

    std::fs::remove_file(&remote).ok();
    t.close().await.unwrap();
}

#[tokio::test]
async fn downloading_a_missing_file_is_an_error_and_commits_nothing() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("nope.bin");

    let err = t
        .download(
            &format!("{}/does-not-exist.bin", rig.sandbox),
            &local,
            &mut |_| std::ops::ControlFlow::Continue(()),
        )
        .await
        .expect_err("a missing source must fail");

    assert!(matches!(err, TransportError::Transfer { .. }));
    assert!(
        !local.exists(),
        "nothing may appear at the destination path"
    );
    t.close().await.unwrap();
}

#[tokio::test]
async fn realpath_answers_from_the_server_not_from_us() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;

    // "." is whatever the server dropped the session into. We must not assume
    // it — the point of asking is that only the server knows.
    let here = t.realpath(".").await.expect("realpath .");
    assert!(
        here.starts_with('/'),
        "an absolute path is the whole contract, got {here:?}"
    );

    // A path with a `..` in it must come back resolved, because a pane header
    // showing `releases/assets/..` would be technically true and useless.
    let noisy = format!("{}/assets/..", rig.sandbox);
    assert_eq!(
        t.realpath(&noisy).await.expect("realpath with .."),
        rig.sandbox,
        "the server should collapse the traversal"
    );

    // Resolving a path that does not exist SUCCEEDS. SSH_FXP_REALPATH is
    // name resolution, not a stat: OpenSSH hands back the canonical spelling of
    // a name whether or not anything is there. Pinned as a test because the
    // tempting reading is the opposite one — a caller that treats a successful
    // realpath as "the directory is there" will navigate a pane into nothing
    // and blame the listing. `list_dir` is what proves existence.
    let missing = format!("{}/definitely-not-here", rig.sandbox);
    assert_eq!(
        t.realpath(&missing).await.expect("realpath resolves names"),
        missing
    );
    assert!(matches!(
        t.list_dir(&missing).await,
        Err(TransportError::ListDir { .. })
    ));

    t.close().await.expect("clean close");
}

#[tokio::test]
async fn size_of_reports_the_servers_number_before_any_transfer() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;

    // setup.sh writes exactly 2_400_000 bytes. Knowing this *before* the
    // transfer is the whole point: it is what lets a queue show a progress bar
    // rather than a running byte count.
    assert_eq!(
        t.size_of(&format!("{}/app.js", rig.sandbox))
            .await
            .expect("size of app.js"),
        2_400_000
    );

    // A directory has a size too, and it is not the size of its contents — the
    // caller must not treat this as "how much there is to transfer" for a tree.
    assert!(t.size_of(&rig.sandbox).await.is_ok());

    // Missing is an error, not zero. Zero would render as a completed transfer.
    assert!(matches!(
        t.size_of(&format!("{}/not-here", rig.sandbox)).await,
        Err(TransportError::Transfer { .. })
    ));

    t.close().await.expect("clean close");
}

#[tokio::test]
async fn ssh_resolves_what_we_only_enumerated() {
    let Some(rig) = rig() else { return };

    // The split this module exists to keep: we read the *names* out of the
    // config, and ssh says what each one means. Nothing here connects — `-G`
    // resolves configuration and stops — so this passes with the rig's sshd
    // down; it needs a real ssh and a real config, which is the point.
    let names = owlery_transport::hosts::aliases(&rig.ssh_config);
    assert_eq!(names, ["spike-direct", "spike-behind-jump"]);

    let direct = owlery_transport::hosts::resolve(&Target {
        host: "spike-direct".into(),
        config_file: Some(rig.ssh_config.clone()),
    })
    .await
    .expect("resolve spike-direct");
    assert_eq!(direct.host_name, "127.0.0.1");
    assert_eq!(direct.port, 2222);
    assert!(!direct.user.is_empty(), "ssh always fills in a user");
    assert_eq!(
        direct.proxy_jump, None,
        "the direct alias jumps through nothing"
    );
    assert!(
        direct.identity_files.iter().any(|f| f.contains("id_spike")),
        "the rig's key should be the identity: {:?}",
        direct.identity_files
    );

    // The whole reason we do not resolve configs ourselves: a ProxyJump is
    // ssh's to work out, and it comes back for free.
    let jump = owlery_transport::hosts::resolve(&Target {
        host: "spike-behind-jump".into(),
        config_file: Some(rig.ssh_config.clone()),
    })
    .await
    .expect("resolve spike-behind-jump");
    assert_eq!(jump.proxy_jump.as_deref(), Some("spike-direct"));
}

#[tokio::test]
async fn create_dir_makes_parents_and_tolerates_what_is_already_there() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;

    let root = format!("{}/uploads/mkdir-test", rig.sandbox);
    let deep = format!("{root}/a/b/c");
    // Clean slate even if a previous run died half-way.
    let _ = std::fs::remove_dir_all(&root);

    t.create_dir(&deep).await.expect("create a nested path");
    assert!(
        std::path::Path::new(&deep).is_dir(),
        "every level should exist"
    );
    assert!(std::path::Path::new(&format!("{root}/a")).is_dir());

    // Idempotent. A transfer of three files into one new folder calls this
    // three times, and the second must not fail.
    t.create_dir(&deep).await.expect("second call is fine");

    // A path whose parent is a *file* cannot be made, and must say so rather
    // than reporting success and losing the transfer later.
    let file = format!("{}/app.js", rig.sandbox);
    assert!(t.create_dir(&format!("{file}/nope")).await.is_err());

    std::fs::remove_dir_all(&root).expect("clean up");
    t.close().await.expect("clean close");
}

#[tokio::test]
async fn an_upload_is_flushed_to_the_servers_disk_before_it_is_committed() {
    let Some(rig) = rig() else { return };
    // The concrete type, not the boxed trait: the capability question is about
    // this arm, and putting it on `Transport` would be a general trait carrying
    // one arm's extension.
    let mut t = SystemSsh::connect(&Target {
        host: "spike-direct".into(),
        config_file: Some(rig.ssh_config.clone()),
    })
    .await
    .expect("connect");

    // OpenSSH's sftp-server has offered `fsync@openssh.com` for years. If that
    // ever stops being true the upload path silently loses its durability
    // guarantee, so the assertion is on the capability and not only on the
    // behaviour — a passing transfer would not tell us the fsync happened.
    assert!(
        t.supports_fsync(),
        "the rig's sftp-server should offer fsync@openssh.com"
    );

    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("durable.bin");
    std::fs::write(&local, vec![b'd'; 4096]).unwrap();
    let remote = format!("{}/uploads/durable-{}.bin", rig.sandbox, std::process::id());

    t.upload(
        &local,
        &remote,
        &mut |_| std::ops::ControlFlow::Continue(()),
    )
    .await
    .expect("upload");
    assert_eq!(std::fs::metadata(&remote).unwrap().len(), 4096);

    std::fs::remove_file(&remote).ok();
    Box::new(t).close().await.expect("clean close");
}

// ---------------------------------------------------------------------------
// Deleting and renaming
//
// These are the operations with no `.filepart` staging to fall back on: a
// delete that goes wrong has already happened. The rig is the only place the
// server's real answers can be checked — an empty-directory refusal and a
// posix-rename replace are both server behaviour, not ours.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_file_is_removed_and_a_missing_one_is_a_remove_error() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;

    let path = format!("{}/uploads/gone-{}.txt", rig.sandbox, std::process::id());
    std::fs::write(&path, b"delete me").expect("stage a file to delete");

    t.remove_file(&path).await.expect("remove the file");
    assert!(
        !Path::new(&path).exists(),
        "the file is actually gone, not just reported gone"
    );

    // Deleting what is not there is an error rather than a quiet success. The
    // opposite contract is tempting — "it is gone either way" — but a caller
    // that deletes a tree deepest-first uses the failure to notice it got the
    // order wrong, and a delete that always succeeds cannot tell it.
    let err = t
        .remove_file(&path)
        .await
        .expect_err("removing it twice cannot succeed");
    assert!(
        matches!(err, TransportError::Remove { .. }),
        "a failed delete is a Remove error, not something the UI has to \
         string-match: {err:?}"
    );

    Box::new(t).close().await.expect("clean close");
}

#[tokio::test]
async fn a_directory_is_only_removed_once_it_is_empty() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;

    let dir = format!("{}/uploads/tree-{}", rig.sandbox, std::process::id());
    let file = format!("{dir}/inside.txt");
    t.create_dir(&dir).await.expect("make the directory");
    std::fs::write(&file, b"contents").expect("put something in it");

    // The refusal is the safety net that makes "expand the tree, deepest
    // first" checkable instead of hopeful. A recursive delete that got its
    // order wrong would otherwise take the contents with it silently.
    let err = t
        .remove_dir(&dir)
        .await
        .expect_err("a directory with a file in it must not be removed");
    assert!(
        matches!(err, TransportError::Remove { .. }),
        "not-empty arrives as a Remove error: {err:?}"
    );
    assert!(
        Path::new(&file).exists(),
        "and the refusal left the contents alone"
    );

    t.remove_file(&file).await.expect("remove the contents");
    t.remove_dir(&dir).await.expect("now it is empty");
    assert!(!Path::new(&dir).exists());

    Box::new(t).close().await.expect("clean close");
}

#[tokio::test]
async fn a_rename_refuses_the_name_of_a_file_that_already_exists() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;

    let pid = std::process::id();
    let from = format!("{}/uploads/from-{pid}.txt", rig.sandbox);
    let onto = format!("{}/uploads/onto-{pid}.txt", rig.sandbox);
    std::fs::write(&from, b"the file being renamed").expect("stage the source");
    std::fs::write(&onto, b"the file already called that").expect("stage the obstacle");

    // This is the whole reason `rename` is not a one-line delegation. SFTP's
    // rename replaces, and `posix-rename` — which this server offers — replaces
    // atomically, so the obvious implementation destroys `onto` without a word.
    let err = t
        .rename(&from, &onto)
        .await
        .expect_err("renaming onto an existing file must be refused");
    assert!(
        matches!(&err, TransportError::Exists { path } if path == &onto),
        "and refused by a variant the UI can recognise, so it can ask: {err:?}"
    );
    assert_eq!(
        std::fs::read(&onto).unwrap(),
        b"the file already called that",
        "the file that was in the way is untouched"
    );
    assert!(Path::new(&from).exists(), "and so is the source");

    // The ordinary case still works.
    let to = format!("{}/uploads/to-{pid}.txt", rig.sandbox);
    t.rename(&from, &to).await.expect("rename to a free name");
    assert!(!Path::new(&from).exists());
    assert_eq!(std::fs::read(&to).unwrap(), b"the file being renamed");

    for p in [&onto, &to] {
        std::fs::remove_file(p).ok();
    }
    Box::new(t).close().await.expect("clean close");
}

#[tokio::test]
async fn a_directory_can_be_renamed_too() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;

    // Worth its own test because the UI offers one rename action over a mixed
    // selection: if directories needed a different call, the action would work
    // on some rows and not others for a reason nothing on screen explains.
    let pid = std::process::id();
    let from = format!("{}/uploads/dir-from-{pid}", rig.sandbox);
    let to = format!("{}/uploads/dir-to-{pid}", rig.sandbox);
    t.create_dir(&from).await.expect("make it");
    std::fs::write(format!("{from}/kept.txt"), b"still here").expect("with contents");

    t.rename(&from, &to).await.expect("rename the directory");
    assert!(!Path::new(&from).exists());
    assert_eq!(
        std::fs::read(format!("{to}/kept.txt")).unwrap(),
        b"still here",
        "renaming a directory carries what is inside it"
    );

    std::fs::remove_dir_all(&to).ok();
    Box::new(t).close().await.expect("clean close");
}

/// The exact failure once seen by hand, against a real server.
///
/// The unit tests in `src/error.rs` classify `std::io::Error`, which is the easy
/// half. This is the half that matters: an `SSH_FX_PERMISSION_DENIED` coming
/// back from a real sftp-server, wrapped by the client library, boxed by us, and
/// then recovered by **downcasting** rather than by reading the message. If the
/// dependency ever changes how it wraps its errors, the downcast stops matching
/// and the user silently gets library boilerplate again — which is precisely how
/// this shipped in the first place.
#[tokio::test]
async fn an_unreadable_directory_is_explained_rather_than_dumped() {
    let Some(rig) = rig() else { return };
    let mut ssh = connect(&rig, "spike-direct").await;

    // A directory the server can see and this user cannot enter. Created and
    // torn down here so the rig's own fixtures are untouched.
    // Under `uploads/`, never the sandbox root. `direct_connection_lists_the_sandbox`
    // asserts the root's contents exactly — deliberately, because that is what
    // catches an entry being hidden — and tests in a binary run in parallel, so
    // a directory created here for a moment appeared in *its* listing and failed
    // it perhaps one run in three. Its comment says this rule; this test broke it.
    let locked = format!("{}/uploads/locked-{}", rig.sandbox, std::process::id());
    let _ = std::fs::create_dir(&locked);
    let mut perms = std::fs::metadata(&locked)
        .expect("the new directory")
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o000);
    std::fs::set_permissions(&locked, perms).expect("lock it");

    let err = ssh.list_dir(&locked).await.expect_err("it must refuse");

    // Put the permissions back before asserting, so a failure here does not
    // leave a directory the next run cannot clean up.
    let mut perms = std::fs::metadata(&locked)
        .expect("still there")
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    let _ = std::fs::set_permissions(&locked, perms);
    let _ = std::fs::remove_dir(&locked);

    assert_eq!(
        err.reason(),
        owlery_transport::Reason::Denied,
        "a real SSH_FX_PERMISSION_DENIED must classify, or the downcast has \
         stopped matching what the library actually returns: {}",
        owlery_transport::describe(&err)
    );

    let said = owlery_transport::plain(&err);
    assert_eq!(
        said,
        format!("You do not have permission to open {locked} on the server.")
    );
    // The regression, spelled out: this is what the user used to be shown.
    for leak in ["Sftp server", "Err Message", "Language Tag", "PermDenied"] {
        assert!(!said.contains(leak), "{leak:?} leaked into: {said}");
    }
    // And the chain is still there for the log, because a bug report needs it.
    assert!(
        owlery_transport::describe(&err).contains("Permission denied"),
        "the cause chain must survive for the log"
    );

    // The streaming adapter wraps the same real server status inside
    // io::Error. Exercise its get_ref() path without constructing a library
    // SftpErrMsg, which has no public constructor.
    let TransportError::ListDir { path, source } = err else {
        panic!("expected the directory's underlying server error")
    };
    let wrapped = TransportError::ListDir {
        path,
        source: Box::new(std::io::Error::other(source)),
    };
    assert_eq!(wrapped.reason(), owlery_transport::Reason::Denied);
    assert_eq!(owlery_transport::plain(&wrapped), said);
}

#[tokio::test]
async fn guarded_commit_cannot_replace_a_late_destination() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let stage = format!("{}/uploads/guard-stage-{}", rig.sandbox, std::process::id());
    let destination = format!(
        "{}/uploads/guard-target-{}",
        rig.sandbox,
        std::process::id()
    );
    std::fs::write(&stage, "complete uploaded version").unwrap();
    std::fs::write(&destination, "another writer arrived").unwrap();
    assert!(t.commit_upload(&stage, &destination, false).await.is_err());
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "another writer arrived"
    );
    std::fs::remove_file(&destination).unwrap();
    t.commit_upload(&stage, &destination, false).await.unwrap();
    std::fs::remove_file(&stage).unwrap();
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "complete uploaded version"
    );
    std::fs::write(&stage, "next guarded version").unwrap();
    t.commit_upload(&stage, &destination, true).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "next guarded version"
    );
    assert!(!std::path::Path::new(&stage).exists());
    std::fs::remove_file(&destination).unwrap();
    t.close().await.unwrap();
}

#[tokio::test]
async fn parallel_listings_keep_input_order_and_individual_failures() {
    let Some(rig) = rig() else { return };
    let uploads = Path::new(&rig.sandbox).parent().unwrap().join("uploads");
    let directory = tempfile::Builder::new()
        .prefix("parallel-list-")
        .tempdir_in(uploads)
        .unwrap();
    let mut paths = Vec::new();
    for i in 0..7 {
        let p = directory.path().join(format!("dir{i}"));
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join(format!("file{i}")), b"bytes").unwrap();
        paths.push(p.to_string_lossy().into_owned());
    }
    paths.insert(
        3,
        directory
            .path()
            .join("missing")
            .to_string_lossy()
            .into_owned(),
    );
    let mut remote = connect(&rig, "spike-direct").await;
    let results = remote.list_dirs(&paths).await;
    assert_eq!(results.len(), paths.len());
    for (i, result) in results.into_iter().enumerate() {
        if i == 3 {
            assert!(result.is_err());
        } else {
            let number = if i > 3 { i - 1 } else { i };
            assert_eq!(result.unwrap()[0].name, format!("file{number}"));
        }
    }
    remote.close().await.unwrap();
}

#[tokio::test]
async fn staging_links_cannot_redirect_either_half_of_a_transfer() {
    let Some(rig) = rig() else { return };
    let mut t = connect(&rig, "spike-direct").await;
    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("unrelated");
    let src = dir.path().join("source");
    let dst = dir.path().join("copy");
    let part = dir.path().join("copy.filepart");
    std::fs::write(&src, b"only for copy").unwrap();
    for upload in [true, false] {
        std::fs::write(&victim, b"").unwrap();
        std::os::unix::fs::symlink(&victim, &part).unwrap();
        let mut onwards = |_| std::ops::ControlFlow::Continue(());
        let attempt = if upload {
            t.upload(&src, dst.to_str().unwrap(), &mut onwards).await
        } else {
            t.download(src.to_str().unwrap(), &dst, &mut onwards).await
        };
        assert_eq!(std::fs::read(&victim).unwrap(), b"", "upload={upload}");
        assert!(attempt.is_err() && !dst.exists() && part.is_symlink());
        std::fs::remove_file(&part).unwrap();
    }
    t.close().await.unwrap();
}
