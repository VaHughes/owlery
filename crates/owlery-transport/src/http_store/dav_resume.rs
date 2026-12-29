// SPDX-License-Identifier: GPL-3.0-or-later
//! Resumable WebDAV uploads, where the server takes a partial PUT.
//!
//! **Only where the server proves it.** RFC 9110 lets a server write a PUT's
//! `Content-Range` into an existing file, and lets it refuse; it also says a
//! server that does neither must reject the request, and some write the
//! fragment as the whole file instead. So before a user's upload depends on
//! it, each connection writes a private random probe beside the target,
//! overwrites inside it and appends past its end with ranged PUTs, and reads
//! it back. Anything but the exact expected bytes — a refusal (WsgiDAV 4.3
//! answers 400, nginx 501, SabreDAV 400), an ignored range, a different
//! answer — and every upload on that connection is one plain PUT, as before.
//! Apache's mod_dav, as tested on 2026-11-02, passes.
//!
//! **The record of what arrived is local.** An upload above
//! [`CHUNKED_ABOVE`] goes in [`CHUNK`]-sized ranged PUTs to the usual
//! `<name>.filepart`. After each one the server's length is checked, and the
//! offset is written to a record in Owlery's state directory together with the
//! local file's identity (device, inode, size and modification time). A retry
//! continues from that offset only if the record names this staging URL, the
//! local file is still the one it describes, and the server's `.filepart` is at
//! least that long and no longer than the file. Anything else starts again
//! from byte zero with a plain PUT, which truncates. Nothing is written beside
//! the user's file or on the server to remember an upload.
//!
//! **Why not the server's ETag.** A ranged PUT cut off part-way can leave
//! some of its bytes behind (Apache writes in place), which changes the tag
//! while leaving everything below the recorded offset intact. The next chunk
//! is written from the recorded offset, over whatever was left, so the tag
//! would refuse exactly the resume this exists for. The staging name is
//! Owlery's own, the same name a fresh upload overwrites without asking.

use super::{checked, fail, http_error, Error, Http, Unsupported};
use crate::{Progress, Transferred, TransportError};
use reqwest::{
    header::{HeaderMap, HeaderValue},
    Method,
};
use sha2::{Digest, Sha256};
use std::{
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// Uploads larger than this go in ranged chunks, where the server allows.
pub(super) const CHUNKED_ABOVE: u64 = 16 * 1024 * 1024;
/// One ranged PUT. Also the most a cut-off attempt can lose.
pub(super) const CHUNK: u64 = 16 * 1024 * 1024;
/// Records nobody came back for are removed after this long.
const STALE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The local file as it was when the record was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Identity {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}
impl Identity {
    pub fn of(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }
}

/// How far an upload to `url` got, from which local file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Record {
    pub url: String,
    pub local: Identity,
    pub offset: u64,
}
impl Record {
    fn render(&self) -> String {
        let l = &self.local;
        format!(
            "owlery-upload v2\n{}\n{} {} {} {} {} {} {}\n{}\n",
            self.url,
            l.dev,
            l.ino,
            l.size,
            l.mtime,
            l.mtime_nsec,
            l.ctime,
            l.ctime_nsec,
            self.offset
        )
    }
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != "owlery-upload v2" {
            return None;
        }
        let url = lines.next()?.to_owned();
        let mut n = lines.next()?.split(' ');
        let local = Identity {
            dev: n.next()?.parse().ok()?,
            ino: n.next()?.parse().ok()?,
            size: n.next()?.parse().ok()?,
            mtime: n.next()?.parse().ok()?,
            mtime_nsec: n.next()?.parse().ok()?,
            ctime: n.next()?.parse().ok()?,
            ctime_nsec: n.next()?.parse().ok()?,
        };
        let offset = lines.next()?.parse().ok()?;
        Some(Self { url, local, offset })
    }
}

/// Where resume records live: one file per staging URL, named by its hash
/// so no URL ever becomes a path.
#[derive(Debug, Clone)]
pub(super) struct Records {
    dir: Option<PathBuf>,
}
impl Records {
    pub fn default_dir() -> Self {
        let dir = directories::ProjectDirs::from("io", "owlery", "owlery").map(|d| {
            d.state_dir()
                .unwrap_or_else(|| d.data_dir())
                .join("uploads")
        });
        Self { dir }
    }
    pub fn at(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }
    fn file(&self, url: &str) -> Option<PathBuf> {
        let digest = Sha256::digest(url.as_bytes());
        let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Some(self.dir.as_ref()?.join(format!("{name}.resume")))
    }
    pub async fn load(&self, url: &str) -> Option<Record> {
        let text = tokio::fs::read_to_string(self.file(url)?).await.ok()?;
        Record::parse(&text).filter(|r| r.url == url)
    }
    /// Written beside and renamed over, so a crash leaves the previous offset
    /// (which is still true) rather than half a record.
    pub async fn save(&self, record: &Record) -> Result<(), Error> {
        let Some(path) = self.file(&record.url) else {
            return Ok(());
        };
        let dir = path
            .parent()
            .ok_or_else(|| fail("resume record has no folder"))?;
        tokio::fs::create_dir_all(dir).await?;
        tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await?;
        let tmp = path.with_extension("resume.tmp");
        let body = record.render();
        let tmp2 = tmp.clone();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp2)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()
        })
        .await??;
        tokio::fs::rename(&tmp, &path).await?;
        Ok(())
    }
    pub async fn forget(&self, url: &str) {
        if let Some(path) = self.file(url) {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
    /// Remove records untouched for [`STALE`]: uploads given up on without
    /// the queue saying so. Best effort.
    pub async fn prune(&self) {
        let Some(dir) = &self.dir else { return };
        let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
            return;
        };
        let now = SystemTime::now();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let old = entry
                .metadata()
                .await
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age > STALE);
            let ours = entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.ends_with(".resume") || n.ends_with(".resume.tmp"));
            if old && ours {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
}

/// Where a retry may continue from, given what was recorded, what the local
/// file is now, and how long the server's staging file is. Zero means start
/// again.
pub(super) fn resume_point(
    record: Option<&Record>,
    url: &str,
    local: Identity,
    staged_len: Option<u64>,
) -> u64 {
    let Some(record) = record else { return 0 };
    let Some(staged) = staged_len else { return 0 };
    if record.url != url || record.local != local {
        return 0;
    }
    // Shorter than recorded: the server lost bytes it said it had. Longer
    // than the file: not something a cut-off chunk of this file can leave.
    if staged < record.offset || staged > local.size || record.offset > local.size {
        return 0;
    }
    record.offset
}

fn interrupted(path: &str, bytes_done: u64) -> Error {
    Box::new(TransportError::Interrupted {
        path: path.into(),
        bytes_done,
    })
}

impl Http {
    /// Whether ranged PUTs overwrite and append exactly, tried on a private
    /// random file named `probe`. `Ok(false)` for any server that does not.
    pub(super) async fn partial_put_works(&self, probe: &str) -> Result<bool, Error> {
        let url = self.at(probe, false)?;
        checked(
            self.request(Method::PUT, url.clone(), HeaderMap::new())?
                .body("owlery-probe")
                .send()
                .await,
        )
        .await?;
        let outcome: Result<bool, Error> = async {
            for (range, body) in [("bytes 6-11/12", "+PROBE"), ("bytes 12-17/18", "-tail!")] {
                let mut headers = HeaderMap::new();
                headers.insert("content-range", HeaderValue::from_static(range));
                let response = self
                    .request(Method::PUT, url.clone(), headers)?
                    .body(body)
                    .send()
                    .await
                    .map_err(http_error)?;
                if !response.status().is_success() {
                    return Ok(false);
                }
            }
            let response = checked(
                self.request(Method::GET, url.clone(), HeaderMap::new())?
                    .send()
                    .await,
            )
            .await?;
            let body = response.bytes().await.map_err(http_error)?;
            Ok(body.as_ref() == b"owlery+PROBE-tail!")
        }
        .await;
        // Ours, random, and never a collection: an unconditional DELETE is
        // safe, and avoids depending on a strong ETag a moment after a write
        // (Apache's is weak for the first second).
        let cleanup = checked(
            self.request(Method::DELETE, url, HeaderMap::new())?
                .send()
                .await,
        )
        .await;
        let works = outcome?;
        cleanup?;
        Ok(works)
    }

    /// Upload `local` to the staging file `stage` in ranged chunks,
    /// continuing from `records` where they allow.
    pub(super) async fn put_chunked(
        &self,
        local: &Path,
        stage: &str,
        records: &Records,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, Error> {
        let mut file = tokio::fs::File::open(local).await?;
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            return Err(fail("upload source is not a regular file"));
        }
        let total = metadata.len();
        let identity = Identity::of(&metadata);
        let url = self.at(stage, false)?.to_string();
        let record = records.load(&url).await;
        let staged = match &record {
            Some(_) => match self.head(stage).await {
                Ok(h) => super::content_length(&h).ok(),
                Err(_) => None,
            },
            None => None,
        };
        let resumed = resume_point(record.as_ref(), &url, identity, staged);
        if record.is_some() && resumed == 0 {
            records.forget(&url).await;
        }
        if resumed > 0 {
            tracing::info!(stage, resumed, "resuming a WebDAV upload");
        }
        records.prune().await;
        if progress(resumed).is_break() {
            return Err(interrupted(stage, resumed));
        }
        let mut offset = resumed;
        while offset < total {
            let len = CHUNK.min(total - offset);
            let end = offset + len - 1;
            let mut headers = HeaderMap::new();
            headers.insert("content-length", HeaderValue::from(len));
            // The first chunk is a plain PUT: it creates the staging file or
            // truncates whatever an abandoned attempt left in it.
            if offset > 0 {
                headers.insert(
                    "content-range",
                    HeaderValue::from_str(&format!("bytes {offset}-{end}/{total}"))?,
                );
            }
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            let request = self.request(Method::PUT, self.at(stage, false)?, headers)?;
            let file = &mut file;
            let progress = &mut *progress;
            let before = offset;
            let response = super::s3_multipart::send_streamed(request, move |tx| async move {
                let mut sent = 0u64;
                while sent < len {
                    let want = usize::try_from((len - sent).min(super::CHUNK as u64))?;
                    let mut buf = vec![0; want];
                    let got = file.read(&mut buf).await?;
                    if got == 0 {
                        return Err(fail("upload source shrank while reading"));
                    }
                    buf.truncate(got);
                    sent += got as u64;
                    tx.send(buf)
                        .await
                        .map_err(|_| fail("WebDAV upload stopped accepting bytes"))?;
                    if progress(before + sent).is_break() {
                        return Err(interrupted(stage, before + sent));
                    }
                }
                Ok(())
            })
            .await?;
            checked(Ok(response)).await?;
            // Trust the length, not the status: this is where a server that
            // took the range without honoring it would show.
            let now = super::content_length(&self.head(stage).await?)?;
            if now < offset + len || now > total {
                records.forget(&url).await;
                return Err(Box::new(Unsupported(
                    "WebDAV server did not apply a ranged upload as it reported; the staging file was not committed",
                )));
            }
            offset += len;
            records
                .save(&Record {
                    url: url.clone(),
                    local: identity,
                    offset,
                })
                .await?;
        }
        // A file that grew since its size was read would leave bytes behind.
        let mut probe = [0u8; 1];
        file.seek(std::io::SeekFrom::Start(total)).await?;
        if file.read(&mut probe).await? != 0 {
            return Err(fail("upload source grew while reading"));
        }
        let actual = super::content_length(&self.head(stage).await?)?;
        if actual != total {
            return Err(Box::new(TransportError::Verify {
                path: stage.into(),
                expected: total,
                actual,
            }));
        }
        records.forget(&url).await;
        Ok(Transferred {
            total,
            resumed_from: resumed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(size: u64) -> Identity {
        Identity {
            dev: 1,
            ino: 2,
            size,
            mtime: 3,
            mtime_nsec: 4,
            ctime: 5,
            ctime_nsec: 6,
        }
    }
    fn record(offset: u64) -> Record {
        Record {
            url: "https://h/dav/a%20b.filepart".into(),
            local: identity(100),
            offset,
        }
    }

    #[test]
    fn a_record_round_trips_and_rejects_anything_else() {
        let r = record(64);
        assert_eq!(Record::parse(&r.render()), Some(r));
        assert_eq!(Record::parse("owlery-upload v2\n"), None);
        assert_eq!(
            Record::parse("owlery-upload v1\nold\n1 2 100 3 4\n64\n"),
            None
        );
        assert_eq!(Record::parse(""), None);
    }

    #[test]
    fn resume_only_from_the_same_file_and_a_server_copy_that_covers_it() {
        let url = "https://h/dav/a%20b.filepart";
        let r = record(64);
        assert_eq!(resume_point(Some(&r), url, identity(100), Some(64)), 64);
        // A cut-off chunk left extra bytes: still the recorded offset.
        assert_eq!(resume_point(Some(&r), url, identity(100), Some(80)), 64);
        // Nothing recorded, or no file on the server.
        assert_eq!(resume_point(None, url, identity(100), Some(64)), 0);
        assert_eq!(resume_point(Some(&r), url, identity(100), None), 0);
        // The server has less than it acknowledged.
        assert_eq!(resume_point(Some(&r), url, identity(100), Some(63)), 0);
        // More than this file could have put there.
        assert_eq!(resume_point(Some(&r), url, identity(100), Some(101)), 0);
        // A different local file, or the same one touched since.
        let mut touched = identity(100);
        touched.mtime_nsec += 1;
        assert_eq!(resume_point(Some(&r), url, touched, Some(64)), 0);
        let mut preserved = identity(100);
        preserved.ctime_nsec += 1;
        assert_eq!(resume_point(Some(&r), url, preserved, Some(64)), 0);
        assert_eq!(resume_point(Some(&r), url, identity(99), Some(64)), 0);
        // A record for another staging URL.
        assert_eq!(
            resume_point(Some(&r), "https://h/dav/other", identity(100), Some(64)),
            0
        );
    }

    #[tokio::test]
    async fn records_are_private_keyed_by_url_and_forgettable() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::at(dir.path().join("uploads"));
        let r = record(32);
        records.save(&r).await.unwrap();
        assert_eq!(records.load(&r.url).await, Some(r.clone()));
        assert_eq!(records.load("https://h/dav/other").await, None);
        let mode = std::fs::metadata(dir.path().join("uploads"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        records.forget(&r.url).await;
        assert_eq!(records.load(&r.url).await, None);
    }
}
