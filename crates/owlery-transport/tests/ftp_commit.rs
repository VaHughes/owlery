// SPDX-License-Identifier: GPL-3.0-or-later

//! A loopback FTP server that refuses commits or sends incomplete listings.
//! These failure modes are not exposed by the usual pyftpdlib rig.

use owlery_transport::{Ftp, FtpTarget, PlaintextWarning, Transport};
use std::ops::ControlFlow;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[derive(Clone, Copy, PartialEq)]
enum Failure {
    Rename,
    Size,
    List,
    Mlsd,
    Hidden,
}

async fn exercise(content: &[u8], failure: Failure) -> Vec<String> {
    let listing = matches!(failure, Failure::List | Failure::Mlsd | Failure::Hidden);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = BufReader::new(read).lines();
        let data = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = data.local_addr().unwrap().port();
        let pasv = format!("227 Passive (127,0,0,1,{},{})", p / 256, p % 256);
        let mut commands = Vec::new();
        let mut received = Vec::new();
        let mut stored = false;
        write.write_all(b"220 Ready\r\n").await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let command = line.split_whitespace().next().unwrap();
            commands.push(command.to_owned());
            let reply = match command {
                "USER" => "331 Password required".into(),
                "PASS" => "230 Welcome".into(),
                "TYPE" => "200 Binary".into(),
                "FEAT" if matches!(failure, Failure::Mlsd | Failure::Hidden) => {
                    "211-Features\r\n MLST type*;size*;\r\n211 End".into()
                }
                "OPTS" => "200 Options".into(),
                "MLST" => "550 Not available".into(),
                "FEAT" => "500 Not supported".into(),
                "SIZE" if line == "SIZE /live" => "213 123".into(),
                "SIZE" if !stored => "550 Missing".into(),
                "SIZE" if failure == Failure::Rename => format!("213 {}", received.len()),
                "SIZE" => "451 Unable to inspect upload".into(),
                "PASV" => pasv.clone(),
                "LIST" | "MLSD" => {
                    let first = if command == "LIST" {
                        "-rw-r--r-- 1 user group 4 Oct 15 2024 visible"
                    } else {
                        "type=file;size=4; visible"
                    };
                    write.write_all(b"150 Sending listing\r\n").await.unwrap();
                    let (mut stream, _) = data.accept().await.unwrap();
                    stream
                        .write_all(format!("{first}\r\nunreadable\r\n").as_bytes())
                        .await
                        .unwrap();
                    "226 Listed".into()
                }
                "STOR" => {
                    write
                        .write_all(b"150 Opening data connection\r\n")
                        .await
                        .unwrap();
                    let (mut stream, _) = data.accept().await.unwrap();
                    stream.read_to_end(&mut received).await.unwrap();
                    stored = true;
                    "226 Stored".into()
                }
                "RNFR" => "350 Ready to rename".into(),
                "RNTO" => "550 Rename refused".into(),
                "RMD" => "250 Directory removed".into(),
                "DELE" => "250 Deleted".into(),
                "QUIT" => "221 Goodbye".into(),
                _ => panic!("unexpected FTP command {command}"),
            };
            write
                .write_all(format!("{reply}\r\n").as_bytes())
                .await
                .unwrap();
            if command == "QUIT" {
                break;
            }
        }
        assert_eq!(stored, !listing, "unexpected transfer state");
        (received, commands)
    });
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    tokio::fs::write(&source, content).await.unwrap();
    let warning = PlaintextWarning::for_host("127.0.0.1");
    let target = FtpTarget::plaintext(warning, port, "test", "fixture");
    let mut ftp = Ftp::connect(&target).await.unwrap();
    ftp.set_resume_dir(scratch.path().join("resume"));
    if failure == Failure::Hidden {
        ftp.rename("/from", "/live").await.unwrap_err();
    } else if listing {
        let err = ftp
            .list_dir("/")
            .await
            .expect_err("must not hide an unreadable row");
        assert!(
            owlery_transport::plain(&err).contains("unreadable entry"),
            "{err:?}"
        );
        let _ = ftp.remove_dir("/folder").await;
    } else {
        ftp.upload(&source, "/live", &mut |_| ControlFlow::Continue(()))
            .await
            .unwrap_err();
    }
    Box::new(ftp).close().await.unwrap();
    let (received, commands) = server.await.unwrap();
    assert_eq!(received, content);
    commands
}

#[tokio::test]
async fn a_refused_rename_must_not_delete_the_original() {
    let commands = tokio::time::timeout(Duration::from_secs(5), exercise(b"new", Failure::Rename))
        .await
        .unwrap();
    assert!(!commands.iter().any(|c| c == "DELE"), "{commands:?}");
    assert_eq!(commands.iter().filter(|c| *c == "RNTO").count(), 1);
}

#[tokio::test]
async fn an_unverified_empty_upload_must_not_replace_a_file() {
    let commands = tokio::time::timeout(Duration::from_secs(5), exercise(b"", Failure::Size))
        .await
        .unwrap();
    assert!(!commands.iter().any(|c| c == "RNFR"), "{commands:?}");
}

#[tokio::test]
async fn one_malformed_entry_makes_the_whole_ftp_listing_incomplete() {
    for (failure, command) in [(Failure::List, "LIST"), (Failure::Mlsd, "MLSD")] {
        let commands = tokio::time::timeout(Duration::from_secs(5), exercise(b"", failure))
            .await
            .unwrap();
        assert!(commands.iter().any(|c| c == command), "{commands:?}");
        assert!(!commands.iter().any(|c| c == "RMD"), "{commands:?}");
    }
}

#[tokio::test]
async fn rename_must_not_trust_a_missing_mlst_entry_when_size_sees_the_file() {
    let commands = tokio::time::timeout(Duration::from_secs(5), exercise(b"", Failure::Hidden))
        .await
        .unwrap();
    assert!(!commands.iter().any(|c| c == "RNFR"), "{commands:?}");
}
