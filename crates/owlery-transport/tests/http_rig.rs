// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional live HTTP fixtures. Start isolated WsgiDAV and moto with
//! tests/http_fixture.py; no account, network provider or existing rig is used.
use owlery_transport::{S3Address, Transport, TransportError, WebDav, WebDavAddress, S3};
use std::ops::ControlFlow;

async fn exercise(mut remote: Box<dyn Transport>, dav: bool) {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let bytes = (0..512_000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    std::fs::write(&source, &bytes).unwrap();
    remote.create_dir("/test/sub").await.unwrap();
    let mut progress = |_| ControlFlow::Continue(());
    let remote_path = if dav {
        "/test/sub/snow ☃ + %#.bin"
    } else {
        "/test/sub/snow ☃ + %#?.bin"
    };
    let sent = remote
        .upload(&source, remote_path, &mut progress)
        .await
        .unwrap();
    assert_eq!(sent.total, bytes.len() as u64);
    let local = || std::fs::File::open(&source).unwrap();
    assert!(remote
        .matches_file(remote_path, local(), sent.total, &mut progress)
        .await
        .unwrap()
        .is_some());
    let mut edited = bytes.clone();
    *edited.last_mut().unwrap() ^= 1;
    std::fs::write(&source, &edited).unwrap();
    assert!(remote
        .matches_file(remote_path, local(), sent.total, &mut progress)
        .await
        .unwrap()
        .is_none());
    std::fs::write(&source, &bytes).unwrap();
    assert!(matches!(
        remote
            .matches_file(remote_path, local(), sent.total, &mut |_| {
                ControlFlow::Break(())
            })
            .await,
        Err(TransportError::Interrupted { .. })
    ));
    let rows = remote.list_dir("/test/sub").await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].name, remote_path.rsplit('/').next().unwrap());
    let output = dir.path().join("output");
    let interrupted = remote
        .download(remote_path, &output, &mut |n| {
            if n >= 64_000 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .await;
    assert!(
        matches!(interrupted, Err(TransportError::Interrupted { .. })),
        "{interrupted:?}"
    );
    assert!(!output.exists());
    let done = remote
        .download(remote_path, &output, &mut progress)
        .await
        .unwrap();
    assert!(
        done.resumed_from > 0 && done.resumed_from < done.total,
        "{done:?}"
    );
    assert_eq!(std::fs::read(output).unwrap(), bytes);
    remote
        .upload(&source, "/test/sub/occupied", &mut progress)
        .await
        .unwrap();
    assert!(matches!(
        remote.rename(remote_path, "/test/sub/occupied").await,
        Err(TransportError::Exists { .. })
    ));
    assert_eq!(
        remote.size_of(remote_path).await.unwrap(),
        bytes.len() as u64
    );
    remote
        .rename(remote_path, "/test/sub/renamed")
        .await
        .unwrap();
    // Replacements are conditional, and must work after an initial upload.
    std::fs::write(&source, b"replacement").unwrap();
    remote
        .upload(&source, "/test/sub/occupied", &mut progress)
        .await
        .unwrap();
    assert_eq!(remote.size_of("/test/sub/occupied").await.unwrap(), 11);
    // Another writer changes an object after the last successful check.
    // The final request must use the verified version, even if a fresh
    // HEAD now gives us a perfectly good tag for that writer's bytes.
    let target = "/test/sub/occupied";
    for delete in [true, false] {
        let stage = "/test/sub/stage";
        remote.upload(&source, stage, &mut progress).await.unwrap();
        let verified = remote
            .matches_file(target, local(), 11, &mut progress)
            .await
            .unwrap()
            .unwrap();
        let other = dir.path().join("other");
        std::fs::write(&other, b"other bytes").unwrap();
        remote.upload(&other, target, &mut progress).await.unwrap();
        let result = if delete {
            remote.remove_if_unchanged(target, &verified).await
        } else {
            remote
                .commit_upload_with_progress(stage, target, Some(&verified), &mut progress)
                .await
        };
        assert!(
            matches!(result, Err(TransportError::Changed { .. })),
            "expected a stale version refusal (delete={delete}): {result:?}"
        );
        let kept = dir.path().join("snapshot");
        let mut file = tokio::fs::File::create(&kept).await.unwrap();
        let current = remote
            .read_checked(
                target,
                owlery_transport::ReadCheck::Save(&mut file),
                11,
                &mut progress,
            )
            .await
            .unwrap()
            .unwrap();
        file.sync_all().await.unwrap();
        assert_eq!(std::fs::read(kept).unwrap(), b"other bytes");
        if delete {
            remote.remove_if_unchanged(target, &current).await.unwrap();
            // Even if the name is free, a guarded replacement must
            // never silently become a new upload.
            let missing = remote
                .commit_upload_with_progress(stage, target, Some(&current), &mut progress)
                .await;
            assert!(
                matches!(missing, Err(TransportError::Changed { .. })),
                "{missing:?}"
            );
            assert!(remote.size_of(target).await.is_err());
            remote
                .commit_upload_with_progress(stage, target, None, &mut progress)
                .await
                .unwrap();
        } else {
            remote
                .commit_upload_with_progress(stage, target, Some(&current), &mut progress)
                .await
                .unwrap();
        }
        assert!(remote
            .matches_file(target, local(), 11, &mut progress)
            .await
            .unwrap()
            .is_some());
    }
    assert!(remote.remove_dir("/test/sub").await.is_err());
    remote.remove_file("/test/sub/renamed").await.unwrap();
    remote.remove_file("/test/sub/occupied").await.unwrap();
    if dav {
        assert!(remote.remove_dir("/test/sub").await.is_err());
    } else {
        remote.remove_dir("/test/sub").await.unwrap();
    }
    remote.close().await.unwrap();
}
#[tokio::test]
async fn live_s3() {
    let Ok(address) = std::env::var("OWLERY_TEST_S3") else {
        eprintln!("skip: OWLERY_TEST_S3 fixture not configured");
        return;
    };
    let address = S3Address::parse(&address).unwrap().unwrap();
    exercise(
        Box::new(S3::connect(&address, "secret").await.unwrap()),
        false,
    )
    .await;
}
#[tokio::test]
async fn live_webdav() {
    let Ok(address) = std::env::var("OWLERY_TEST_WEBDAV") else {
        eprintln!("skip: OWLERY_TEST_WEBDAV fixture not configured");
        return;
    };
    let address = WebDavAddress::parse(&address).unwrap().unwrap();
    exercise(
        Box::new(WebDav::connect(&address, "secret").await.unwrap()),
        true,
    )
    .await;
}

#[tokio::test]
async fn live_s3_relay_reports_both_legs_and_can_be_cancelled_before_commit() {
    let Ok(address) = std::env::var("OWLERY_TEST_S3") else {
        eprintln!("skip: OWLERY_TEST_S3 fixture not configured");
        return;
    };
    let address = S3Address::parse(&address).unwrap().unwrap();
    let mut remote = S3::connect(&address, "secret").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let body = vec![b'x'; 512_000];
    std::fs::write(&source, &body).unwrap();
    let mut relay_done = 0;
    let sent = remote
        .upload_with_commit_progress(
            &source,
            "/relay/staged",
            &mut |_| ControlFlow::Continue(()),
            &mut |done| {
                relay_done = done;
                ControlFlow::Continue(())
            },
        )
        .await
        .unwrap();
    assert_eq!(sent.total, body.len() as u64);
    assert_eq!(relay_done, 2 * body.len() as u64);
    let result = remote
        .commit_upload_with_progress("/relay/staged", "/relay/cancelled", None, &mut |done| {
            if done > 0 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .await;
    assert!(
        matches!(result, Err(TransportError::Interrupted { .. })),
        "{result:?}"
    );
    assert_eq!(
        remote.size_of("/relay/staged").await.unwrap(),
        body.len() as u64
    );
    assert!(remote.size_of("/relay/cancelled").await.is_err());
    remote.remove_file("/relay/staged").await.unwrap();
    Box::new(remote).close().await.unwrap();
}

/// An S3 connection to the fixture, with multipart thresholds small enough to
/// exercise in megabytes: 5 MiB parts (S3's minimum), multipart above 5 MiB,
/// and a "single PUT" ceiling of 6 MiB so a 12 MiB commit goes multipart too.
async fn small_parts() -> Option<S3> {
    let address = std::env::var("OWLERY_TEST_S3").ok()?;
    let secret = std::env::var("OWLERY_TEST_S3_SECRET").unwrap_or_else(|_| "secret".into());
    let address = S3Address::parse(&address).unwrap().unwrap();
    let mut s3 = S3::connect(&address, &secret).await.unwrap();
    s3.set_limits(owlery_transport::S3Limits {
        single_put: 6 * MIB,
        min_part: 5 * MIB,
        multipart_above: 5 * MIB,
    });
    Some(s3)
}
const MIB: u64 = 1024 * 1024;
fn pattern(len: u64, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i % 251) as u8).wrapping_add(seed))
        .collect()
}
async fn fetch(s3: &mut S3, remote: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    s3.download(remote, &out, &mut |_| ControlFlow::Continue(()))
        .await
        .unwrap();
    std::fs::read(out).unwrap()
}
/// Stop the upload once `at` bytes have been reported.
fn stop_at(at: u64) -> impl FnMut(u64) -> ControlFlow<()> {
    move |n| {
        if n >= at {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

#[tokio::test]
async fn live_s3_multipart_upload_resumes_only_from_parts_holding_these_bytes() {
    let Some(mut s3) = small_parts().await else {
        eprintln!("skip: OWLERY_TEST_S3 fixture not configured");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let mut bytes = pattern(12 * MIB + 123, 0);
    std::fs::write(&source, &bytes).unwrap();
    let remote = "/multipart/big ☃.bin";

    // Cut in part 2: part 1 is on the server, part 2 is not.
    let cut = s3.upload(&source, remote, &mut stop_at(7 * MIB)).await;
    assert!(
        matches!(cut, Err(TransportError::Interrupted { .. })),
        "{cut:?}"
    );
    assert!(s3.size_of(remote).await.is_err(), "nothing committed");
    let mut first_report = None;
    let done = s3
        .upload(&source, remote, &mut |n| {
            first_report.get_or_insert(n);
            ControlFlow::Continue(())
        })
        .await
        .unwrap();
    assert_eq!(done.resumed_from, 5 * MIB, "{done:?}");
    assert_eq!(
        first_report,
        Some(5 * MIB),
        "the resume point is the first report"
    );
    assert_eq!(fetch(&mut s3, remote).await, bytes);

    // A local edit inside the part the server already holds: that part is
    // not these bytes any more, so nothing is reused.
    let cut = s3
        .upload(&source, "/multipart/edited", &mut stop_at(7 * MIB))
        .await;
    assert!(
        matches!(cut, Err(TransportError::Interrupted { .. })),
        "{cut:?}"
    );
    bytes[100] ^= 0xff;
    std::fs::write(&source, &bytes).unwrap();
    let done = s3
        .upload(&source, "/multipart/edited", &mut |_| {
            ControlFlow::Continue(())
        })
        .await
        .unwrap();
    assert_eq!(done.resumed_from, 0, "{done:?}");
    assert_eq!(fetch(&mut s3, "/multipart/edited").await, bytes);

    // A shorter file: the first part is still byte-for-byte the same, so it
    // is reused; nothing past the new end may survive into the object.
    let cut = s3
        .upload(&source, "/multipart/resized", &mut stop_at(7 * MIB))
        .await;
    assert!(
        matches!(cut, Err(TransportError::Interrupted { .. })),
        "{cut:?}"
    );
    bytes.truncate(11 * MIB as usize);
    std::fs::write(&source, &bytes).unwrap();
    let done = s3
        .upload(&source, "/multipart/resized", &mut |_| {
            ControlFlow::Continue(())
        })
        .await
        .unwrap();
    assert_eq!(done.resumed_from, 5 * MIB, "{done:?}");
    assert_eq!(fetch(&mut s3, "/multipart/resized").await, bytes);

    // Discarding an abandoned upload leaves nothing to resume.
    let cut = s3
        .upload(&source, "/multipart/discarded", &mut stop_at(7 * MIB))
        .await;
    assert!(
        matches!(cut, Err(TransportError::Interrupted { .. })),
        "{cut:?}"
    );
    s3.discard_partial_upload("/multipart/discarded.filepart")
        .await
        .unwrap();
    let done = s3
        .upload(&source, "/multipart/discarded", &mut |_| {
            ControlFlow::Continue(())
        })
        .await
        .unwrap();
    assert_eq!(done.resumed_from, 0, "{done:?}");
    // Only private staging names are ever discarded.
    assert!(s3
        .discard_partial_upload("/multipart/discarded")
        .await
        .is_err());

    for p in [
        remote,
        "/multipart/edited",
        "/multipart/resized",
        "/multipart/discarded",
    ] {
        s3.remove_file(p).await.unwrap();
    }
}

#[tokio::test]
async fn live_s3_complete_stage_is_not_sent_twice_and_large_commits_are_guarded() {
    let Some(mut s3) = small_parts().await else {
        eprintln!("skip: OWLERY_TEST_S3 fixture not configured");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let bytes = pattern(12 * MIB + 7, 3);
    std::fs::write(&source, &bytes).unwrap();

    // The stage completes, then the commit is stopped before it writes.
    let stopped = s3
        .upload_with_commit_progress(
            &source,
            "/large/target",
            &mut |_| ControlFlow::Continue(()),
            &mut |_| ControlFlow::Break(()),
        )
        .await;
    assert!(
        matches!(stopped, Err(TransportError::Interrupted { .. })),
        "{stopped:?}"
    );
    assert_eq!(
        s3.size_of("/large/target.filepart").await.unwrap(),
        bytes.len() as u64
    );
    assert!(s3.size_of("/large/target").await.is_err());
    // The retry recognizes the finished stage and sends nothing again; the
    // commit, 12 MiB past a 6 MiB single-PUT ceiling, goes multipart.
    let mut relayed = 0;
    let done = s3
        .upload_with_commit_progress(
            &source,
            "/large/target",
            &mut |_| ControlFlow::Continue(()),
            &mut |n| {
                relayed = n;
                ControlFlow::Continue(())
            },
        )
        .await
        .unwrap();
    assert_eq!(done.resumed_from, bytes.len() as u64, "{done:?}");
    assert_eq!(relayed, 2 * bytes.len() as u64);
    assert_eq!(fetch(&mut s3, "/large/target").await, bytes);
    assert!(
        s3.size_of("/large/target.filepart").await.is_err(),
        "stage removed"
    );

    // A large no-clobber rename onto an existing key is refused, and the
    // existing object is untouched.
    std::fs::write(&source, pattern(12 * MIB, 9)).unwrap();
    s3.upload(&source, "/large/other", &mut |_| ControlFlow::Continue(()))
        .await
        .unwrap();
    let refused = s3.rename("/large/other", "/large/target").await;
    assert!(
        matches!(refused, Err(TransportError::Exists { .. })),
        "{refused:?}"
    );
    assert_eq!(fetch(&mut s3, "/large/target").await, bytes);

    // A large *replacement* needs If-Match honored on completion. Where the
    // server does, it replaces; where it does not (moto ignores it), it must
    // refuse and leave the old object exactly as it was.
    let original = s3.file_version("/large/target").await.unwrap();
    let replaced = s3
        .commit_upload_with_progress(
            "/large/other",
            "/large/target",
            Some(&original),
            &mut |_| ControlFlow::Continue(()),
        )
        .await;
    match replaced {
        Ok(()) => assert_eq!(fetch(&mut s3, "/large/target").await, pattern(12 * MIB, 9)),
        Err(e) => {
            let text = owlery_transport::describe(&e);
            assert!(text.contains("does not enforce conditions"), "{text}");
            assert_eq!(fetch(&mut s3, "/large/target").await, bytes);
            s3.remove_file("/large/other").await.unwrap();
        }
    }
    s3.remove_file("/large/target").await.unwrap();
}

/// Against a server that checks SigV4 but enforces no conditional writes
/// (Garage 2.4): the multipart stage, its listing and its resume are signed
/// correctly, and the commit refuses rather than write unguarded.
#[tokio::test]
async fn live_s3_unguarded_server_still_stages_and_resumes_but_never_commits() {
    if std::env::var("OWLERY_TEST_S3_UNGUARDED").is_err() {
        eprintln!("skip: OWLERY_TEST_S3_UNGUARDED fixture not configured");
        return;
    }
    let Some(mut s3) = small_parts().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let bytes = pattern(12 * MIB + 5, 11);
    std::fs::write(&source, &bytes).unwrap();
    let remote = "/unguarded/a b+c.bin";
    let cut = s3.upload(&source, remote, &mut stop_at(7 * MIB)).await;
    assert!(
        matches!(cut, Err(TransportError::Interrupted { .. })),
        "{cut:?}"
    );
    let mut resumed_at = None;
    let refused = s3
        .upload(&source, remote, &mut |n| {
            resumed_at.get_or_insert(n);
            ControlFlow::Continue(())
        })
        .await;
    let text = owlery_transport::describe(&refused.unwrap_err());
    assert!(text.contains("does not enforce conditional"), "{text}");
    assert_eq!(resumed_at, Some(5 * MIB));
    assert!(s3.size_of(remote).await.is_err(), "nothing committed");
    let stage = format!("{remote}.filepart");
    assert_eq!(fetch(&mut s3, &stage).await, bytes);
}

/// A WebDAV upload big enough to go in ranged chunks (16 MiB each) where the
/// server allows: cut in its second chunk, then retried.
async fn dav_resume(address: &str, ranged: bool) {
    let address = WebDavAddress::parse(address).unwrap().unwrap();
    let mut dav = WebDav::connect(&address, "secret").await.unwrap();
    let records = tempfile::tempdir().unwrap();
    dav.set_resume_dir(records.path().join("uploads"));
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let mut bytes = pattern(40 * MIB + 9, 5);
    std::fs::write(&source, &bytes).unwrap();
    dav.create_dir("/ranged").await.unwrap();
    let remote = "/ranged/big ☃ +%.bin";

    let cut = dav.upload(&source, remote, &mut stop_at(20 * MIB)).await;
    assert!(
        matches!(cut, Err(TransportError::Interrupted { .. })),
        "{cut:?}"
    );
    assert!(dav.size_of(remote).await.is_err(), "nothing committed");
    let mut first = None;
    let done = dav
        .upload(&source, remote, &mut |n| {
            first.get_or_insert(n);
            ControlFlow::Continue(())
        })
        .await
        .unwrap();
    let expected = if ranged { 16 * MIB } else { 0 };
    assert_eq!(done.resumed_from, expected, "{done:?}");
    assert_eq!(first, Some(expected));
    let out = dir.path().join("out");
    dav.download(remote, &out, &mut |_| ControlFlow::Continue(()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), bytes);

    // The same path, a changed file: the record no longer describes it.
    let cut = dav
        .upload(&source, "/ranged/edited", &mut stop_at(20 * MIB))
        .await;
    assert!(
        matches!(cut, Err(TransportError::Interrupted { .. })),
        "{cut:?}"
    );
    bytes[3] ^= 0x55;
    std::fs::write(&source, &bytes).unwrap();
    let done = dav
        .upload(
            &source,
            "/ranged/edited",
            &mut |_| ControlFlow::Continue(()),
        )
        .await
        .unwrap();
    assert_eq!(done.resumed_from, 0, "{done:?}");
    dav.download("/ranged/edited", &out, &mut |_| ControlFlow::Continue(()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), bytes);

    // Discarded: the record goes, and the next attempt starts from zero.
    let cut = dav
        .upload(&source, "/ranged/discarded", &mut stop_at(20 * MIB))
        .await;
    assert!(
        matches!(cut, Err(TransportError::Interrupted { .. })),
        "{cut:?}"
    );
    dav.discard_partial_upload("/ranged/discarded.filepart")
        .await
        .unwrap();
    let done = dav
        .upload(&source, "/ranged/discarded", &mut |_| {
            ControlFlow::Continue(())
        })
        .await
        .unwrap();
    assert_eq!(done.resumed_from, 0, "{done:?}");
    assert_eq!(
        std::fs::read_dir(records.path().join("uploads"))
            .map(|d| d.count())
            .unwrap_or(0),
        0,
        "finished uploads leave no records"
    );
}

#[tokio::test]
async fn live_webdav_ranged_upload_resumes_from_the_last_acknowledged_chunk() {
    let Ok(address) = std::env::var("OWLERY_TEST_WEBDAV_RANGED") else {
        eprintln!("skip: OWLERY_TEST_WEBDAV_RANGED fixture (Apache) not configured");
        return;
    };
    dav_resume(&address, true).await;
}

#[tokio::test]
async fn live_webdav_without_ranged_puts_still_uploads_but_starts_again() {
    let Ok(address) = std::env::var("OWLERY_TEST_WEBDAV") else {
        eprintln!("skip: OWLERY_TEST_WEBDAV fixture not configured");
        return;
    };
    dav_resume(&address, false).await;
}

/// The ordinary WebDAV suite against Apache's mod_dav as well as WsgiDAV.
#[tokio::test]
async fn live_webdav_apache() {
    let Ok(address) = std::env::var("OWLERY_TEST_WEBDAV_RANGED") else {
        eprintln!("skip: OWLERY_TEST_WEBDAV_RANGED fixture (Apache) not configured");
        return;
    };
    let address = WebDavAddress::parse(&address).unwrap().unwrap();
    exercise(
        Box::new(WebDav::connect(&address, "secret").await.unwrap()),
        true,
    )
    .await;
}
