// SPDX-License-Identifier: GPL-3.0-or-later
//! A verification read has no resume point. Compare each block as it
//! arrives, so a crash cannot strand a private copy in a temporary folder.

use crate::{Progress, TransportError};
use std::io;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

const BLOCK: usize = 64 * 1024;

/// The version actually read. Only the transport that read it can
/// interpret its identity. Never substitute a fresh tag at commit time.
#[derive(Debug, PartialEq, Eq)]
pub struct RemoteVersion {
    pub(super) length: u64,
    pub(super) identity: Identity,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Identity {
    Attributes {
        modified: Option<i64>,
        unique: Option<String>,
    },
    EntityTag(String),
}

impl RemoteVersion {
    pub(super) fn attributes(length: u64, modified: Option<i64>, unique: Option<String>) -> Self {
        Self {
            length,
            identity: Identity::Attributes { modified, unique },
        }
    }

    #[must_use]
    pub fn length(&self) -> u64 {
        self.length
    }

    /// Stable, bounded queue record for files above the retention limit.
    /// Never put an arbitrary server-supplied identifier in the queue.
    #[must_use]
    pub fn fingerprint(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        digest.update(self.length.to_be_bytes());
        match &self.identity {
            Identity::EntityTag(tag) => {
                digest.update(b"etag");
                digest.update(tag);
            }
            Identity::Attributes { modified, unique } => {
                digest.update(b"attributes");
                digest.update([u8::from(modified.is_some()), u8::from(unique.is_some())]);
                digest.update(modified.unwrap_or_default().to_be_bytes());
                digest.update(unique.as_deref().unwrap_or_default());
            }
        }
        digest.finalize().into()
    }
}

/// What to do with a bounded stream. Inspection is used for hashing and
/// small text comparisons. The caller receives at most the requested
/// number of bytes, even if the server keeps sending.
pub enum ReadCheck<'a> {
    Compare(tokio::fs::File),
    /// A private, newly reserved destination. The owner discards the
    /// result if the server version changes or this read is interrupted.
    Save(&'a mut tokio::fs::File),
    Inspect(&'a mut (dyn FnMut(&[u8]) + Send)),
}

pub(crate) async fn read(
    remote: &str,
    mut source: impl AsyncRead + Unpin,
    mut check: ReadCheck<'_>,
    length: u64,
    progress: &mut Progress<'_>,
) -> Result<bool, TransportError> {
    let failed = |e: io::Error| TransportError::Transfer {
        path: remote.to_owned(),
        source: e.into(),
    };
    let mut received = vec![0; BLOCK];
    let mut expected = Vec::new();
    let mut done = 0;
    loop {
        let n = tokio::time::timeout(Duration::from_secs(60), source.read(&mut received))
            .await
            .map_err(|_| failed(io::ErrorKind::TimedOut.into()))?
            .map_err(failed)?;
        if n == 0 {
            return Ok(done == length
                && match &mut check {
                    ReadCheck::Compare(file) => file.read(&mut [0]).await.map_err(failed)? == 0,
                    ReadCheck::Inspect(_) | ReadCheck::Save(_) => true,
                });
        }
        if n as u64 > length - done {
            return Ok(false);
        }
        done += n as u64;
        if progress(done).is_break() {
            return Err(TransportError::Interrupted {
                path: remote.to_owned(),
                bytes_done: done,
            });
        }
        match &mut check {
            ReadCheck::Compare(file) => {
                expected.resize(n, 0);
                file.read_exact(&mut expected).await.map_err(failed)?;
                if received[..n] != expected {
                    return Ok(false);
                }
            }
            ReadCheck::Inspect(consume) => consume(&received[..n]),
            ReadCheck::Save(file) => file.write_all(&received[..n]).await.map_err(failed)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::ControlFlow;

    async fn check(remote: &[u8], expected: &[u8], length: u64) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original");
        std::fs::write(&path, expected).unwrap();
        read(
            "source",
            remote,
            ReadCheck::Compare(tokio::fs::File::open(path).await.unwrap()),
            length,
            &mut |_| ControlFlow::Continue(()),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn equal_prefixes_and_equal_sizes_do_not_establish_equality() {
        assert!(check(b"", b"", 0).await);
        assert!(!check(b"x", b"", 0).await);
        assert!(!check(b"", b"x", 0).await);
        assert!(!check(b"same", b"same", 5).await);
        assert!(!check(b"ab", b"abc", 3).await);
        assert!(!check(b"abc", b"ab", 2).await);
        let expected = vec![0x5a; BLOCK * 2 + 7];
        let length = expected.len() as u64;
        assert!(check(&expected, &expected, length).await);
        let mut other = expected.clone();
        *other.last_mut().unwrap() ^= 1;
        assert!(!check(&other, &expected, length).await);
    }

    #[tokio::test]
    async fn inspection_never_receives_more_than_the_declared_length() {
        let mut seen = Vec::new();
        let source = vec![1; BLOCK + 20];
        let ok = read(
            "version",
            source.as_slice(),
            ReadCheck::Inspect(&mut |chunk| seen.extend_from_slice(chunk)),
            BLOCK as u64,
            &mut |_| ControlFlow::Continue(()),
        )
        .await
        .unwrap();
        assert!(!ok);
        assert_eq!(seen.len(), BLOCK);
    }

    #[tokio::test]
    async fn comparison_can_stop_before_reading_the_remaining_bytes() {
        let payload = vec![0; BLOCK * 3];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original");
        std::fs::write(&path, &payload).unwrap();
        let mut stream = payload.as_slice();
        let result = read(
            "source",
            &mut stream,
            ReadCheck::Compare(tokio::fs::File::open(path).await.unwrap()),
            payload.len() as u64,
            &mut |_| ControlFlow::Break(()),
        )
        .await;
        assert!(
            matches!(result, Err(TransportError::Interrupted { bytes_done, .. }) if bytes_done == BLOCK as u64)
        );
        assert_eq!(stream.len(), 2 * BLOCK);
    }
}
