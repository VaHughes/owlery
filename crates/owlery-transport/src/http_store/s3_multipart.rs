// SPDX-License-Identifier: GPL-3.0-or-later
//! S3 multipart uploads: objects past one PUT's 5 GiB, and staged uploads that
//! a retry can continue instead of starting again.
//!
//! **The staged upload resumes; the commit does not.** A staged upload goes to
//! `<name>.filepart`, a key that is Owlery's by convention (the same convention
//! that lets a fresh single PUT overwrite it unconditionally). Its unfinished
//! multipart uploads are therefore ours to continue, and ours to abort when we
//! start again. The commit relays into the *user's* key, where an unfinished
//! upload might belong to another tool, so a failed commit aborts its own
//! upload (whose id it holds) and never goes looking for others.
//!
//! **A part is reused only when it is provably these bytes.** Every part a
//! previous attempt left is checked against the local file: the size the plan
//! gives that part number, and an ETag equal to the MD5 of the local range.
//! The first part that fails ends the reused prefix. A bucket whose part ETags
//! are not MD5s (SSE-KMS, SSE-C) never resumes; it uploads again, which is
//! slower and never wrong. Nothing here fails an upload because a fresh part's
//! ETag is not its MD5 — that is the same encryption case, not corruption.
//!
//! **Conditional completion is probed, per condition.** An oversized commit
//! needs CompleteMultipartUpload to honor `If-None-Match: *` (adding) or
//! `If-Match` (replacing). moto, as installed on 2026-11-02, enforces the
//! first and silently ignores the second; Garage 2.4 ignores both. Each is
//! checked against a private random probe before a user key depends on it,
//! and an ignored condition refuses that commit without touching the target.

use super::{checked, child, fail, http_error, path, xml_body, Error, Unsupported, CHUNK, S3};
use crate::{Progress, Transferred, TransportError};
use md5::{Digest, Md5};
use reqwest::{
    header::{HeaderMap, HeaderValue},
    Method, RequestBuilder, Response, StatusCode,
};
use std::{future::Future, path::Path, time::Duration};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use url::Url;

const MIB: u64 = 1024 * 1024;
/// S3's own ceilings: parts per upload, and the largest object.
const MAX_PARTS: u64 = 10_000;
pub(super) const MAX_OBJECT: u64 = 5 * 1024 * 1024 * MIB;
/// Bounds on what a server's listings may make us hold or loop over.
const MAX_UPLOADS: usize = 1_000;
const MAX_PAGES: usize = 100;
/// Hashing reads in bigger slices than the network chunk: it is local disk.
const HASH_CHUNK: usize = 1024 * 1024;

/// When an upload goes multipart, and how big its parts are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The largest object written with one PUT. S3 refuses more than 5 GiB.
    pub single_put: u64,
    /// The smallest part. S3 requires 5 MiB for every part but the last.
    pub min_part: u64,
    /// Staged uploads above this size are multipart, and so resumable.
    pub multipart_above: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            single_put: 5 * 1024 * MIB,
            min_part: 8 * MIB,
            multipart_above: 16 * MIB,
        }
    }
}

/// How an object of `total` bytes is cut into parts. Deterministic in
/// `total` and the minimum, which is what lets a later attempt recognize the
/// parts an earlier one left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Plan {
    pub total: u64,
    pub part_size: u64,
    pub parts: u64,
}
impl Plan {
    pub fn new(total: u64, min_part: u64) -> Result<Self, Error> {
        if total == 0 {
            return Err(fail("an empty object is never multipart"));
        }
        if total > MAX_OBJECT {
            return Err(Box::new(Unsupported("S3 objects are limited to 5 TiB")));
        }
        // Whole MiB, so a plan never depends on an awkward division.
        let needed = total.div_ceil(MAX_PARTS).div_ceil(MIB) * MIB;
        let part_size = min_part.max(1).max(needed);
        let parts = total.div_ceil(part_size);
        if parts > MAX_PARTS {
            return Err(fail("multipart plan exceeds 10000 parts"));
        }
        Ok(Self {
            total,
            part_size,
            parts,
        })
    }
    /// Byte offset and length of 1-based part `n`.
    pub fn range(&self, n: u64) -> (u64, u64) {
        let start = (n - 1) * self.part_size;
        (start, self.part_size.min(self.total - start))
    }
}

/// A part the server holds: its number, the ETag as sent, and its size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Part {
    pub number: u64,
    pub etag: String,
    pub size: u64,
}

/// What a completion must find at the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Condition {
    /// Nothing at the key: `If-None-Match: *`.
    Absent,
    /// Exactly this version: `If-Match`.
    Matches(String),
}
impl Condition {
    fn header(&self) -> Result<(&'static str, HeaderValue), Error> {
        Ok(match self {
            Self::Absent => ("if-none-match", HeaderValue::from_static("*")),
            Self::Matches(tag) => ("if-match", HeaderValue::from_str(tag)?),
        })
    }
}

/// How a completion ended, when the server answered at all.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Completed {
    Done,
    /// The destination condition did not hold. Nothing was written.
    Refused,
}

/// The ETag's opaque value, lowercase and unquoted, for comparing with a
/// digest we computed.
fn bare(tag: &str) -> String {
    tag.trim().trim_matches('"').to_ascii_lowercase()
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The longest run of parts from part 1 whose sizes are what `plan` gives
/// those numbers. Only these can be candidates for reuse.
pub(super) fn usable_prefix(plan: &Plan, parts: &[Part]) -> Vec<Part> {
    let mut sorted: Vec<&Part> = parts.iter().collect();
    sorted.sort_by_key(|p| p.number);
    let mut out = Vec::new();
    for (i, part) in sorted.into_iter().enumerate() {
        let n = i as u64 + 1;
        if part.number != n || n > plan.parts || part.size != plan.range(n).1 {
            break;
        }
        out.push(part.clone());
    }
    out
}

/// The S3 key of a remote path: the path without its leading slash.
fn key_of(p: &str) -> Result<String, Error> {
    let p = path(p)?;
    if p == "/" {
        return Err(fail("the bucket root is not an object"));
    }
    Ok(p.trim_start_matches('/').to_owned())
}

/// `?<flag>&k=v...` — S3's subresource flags (`uploads`) take no value, and
/// some services refuse `uploads=`. Signing canonicalizes both the same way.
fn with_query(mut url: Url, flag: Option<&str>, pairs: &[(&str, &str)]) -> Url {
    url.set_query(flag);
    if !pairs.is_empty() {
        let mut q = url.query_pairs_mut();
        for (k, v) in pairs {
            q.append_pair(k, v);
        }
    }
    url
}

/// Stream a request body from `feed`, polling both halves together so that
/// an interruption drops the request at once, with no detached transfer.
pub(super) async fn send_streamed<F, Fut>(
    request: RequestBuilder,
    feed: F,
) -> Result<Response, Error>
where
    F: FnOnce(tokio::sync::mpsc::Sender<Vec<u8>>) -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
    let stream = futures::stream::unfold(rx, |mut rx| async {
        rx.recv()
            .await
            .map(|bytes| (Ok::<_, std::io::Error>(bytes), rx))
    });
    let send = request.body(reqwest::Body::wrap_stream(stream)).send();
    tokio::pin!(send);
    let feed = feed(tx);
    tokio::pin!(feed);
    tokio::select! {
        result = &mut send => {
            let response = result.map_err(http_error)?;
            // A server that answers before taking the whole body has either
            // refused it (reported by status) or stored less than was meant.
            if response.status().is_success() {
                feed.await?;
            }
            Ok(response)
        }
        result = &mut feed => {
            result?;
            send.await.map_err(http_error)
        }
    }
}

fn interrupted(path: &str, bytes_done: u64) -> Error {
    Box::new(TransportError::Interrupted {
        path: path.into(),
        bytes_done,
    })
}

/// MD5 of `len` bytes of `file` from `start`. Between slices it repeats the
/// report `claimed` — no new bytes, so nothing charged to the bandwidth cap —
/// which is how a long check stays cancellable. `None` when cancelled.
async fn md5_of(
    file: &mut tokio::fs::File,
    start: u64,
    len: u64,
    progress: &mut Progress<'_>,
    claimed: u64,
) -> Result<Option<[u8; 16]>, Error> {
    file.seek(std::io::SeekFrom::Start(start)).await?;
    let mut hasher = Md5::new();
    let mut left = len;
    let mut buf = vec![0; HASH_CHUNK];
    while left > 0 {
        if progress(claimed).is_break() {
            return Ok(None);
        }
        let want = usize::try_from(left.min(HASH_CHUNK as u64))?;
        let n = file.read(&mut buf[..want]).await?;
        if n == 0 {
            return Err(fail("upload source shrank while reading"));
        }
        hasher.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(Some(hasher.finalize().into()))
}

impl S3 {
    /// Upload unfinished uploads at exactly `key`, oldest first as the server
    /// lists them.
    pub(super) async fn uploads_at(&self, key: &str) -> Result<Vec<String>, Error> {
        let mut ids = Vec::new();
        let mut markers: Option<(String, String)> = None;
        for _ in 0..MAX_PAGES {
            let mut pairs = vec![("prefix", key), ("encoding-type", "url")];
            if let Some((k, u)) = &markers {
                pairs.push(("key-marker", k));
                pairs.push(("upload-id-marker", u));
            }
            let url = with_query(self.http.root.clone(), Some("uploads"), &pairs);
            let response = checked(
                self.http
                    .request(Method::GET, url, HeaderMap::new())?
                    .send()
                    .await,
            )
            .await?;
            let body = xml_body(response).await?;
            let doc = roxmltree::Document::parse(&body)?;
            let root = doc.root_element();
            if root.tag_name().name() != "ListMultipartUploadsResult" {
                return Err(fail("invalid S3 multipart upload listing"));
            }
            let encoded = child(root, "EncodingType") == Some("url");
            for upload in root
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "Upload")
            {
                let listed = child(upload, "Key")
                    .ok_or_else(|| fail("S3 multipart listing omitted a key"))?;
                let listed = if encoded {
                    crate::http_address::decode_s3_key(listed)?
                } else {
                    listed.to_owned()
                };
                // A prefix also matches longer keys; only this exact one is
                // the upload being asked about.
                if listed != key {
                    continue;
                }
                let id = child(upload, "UploadId")
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| fail("S3 multipart listing omitted an upload id"))?;
                ids.push(id.to_owned());
                if ids.len() > MAX_UPLOADS {
                    return Err(fail("too many unfinished uploads at one key"));
                }
            }
            match child(root, "IsTruncated") {
                Some("true") => {}
                Some("false") | None => return Ok(ids),
                _ => return Err(fail("S3 multipart listing has an invalid truncation flag")),
            }
            let next = (
                child(root, "NextKeyMarker").unwrap_or_default().to_owned(),
                child(root, "NextUploadIdMarker")
                    .unwrap_or_default()
                    .to_owned(),
            );
            if next.0.is_empty() || markers.as_ref() == Some(&next) {
                return Err(fail("S3 multipart listing did not advance"));
            }
            markers = Some(next);
        }
        Err(fail("S3 multipart listing has too many pages"))
    }

    /// Every part the server holds for upload `id` at `p`.
    pub(super) async fn parts_of(&self, p: &str, id: &str) -> Result<Vec<Part>, Error> {
        let mut parts = Vec::new();
        let mut marker: Option<String> = None;
        for _ in 0..=(MAX_PARTS as usize / 1000 + 1) {
            let mut pairs = vec![("uploadId", id), ("max-parts", "1000")];
            if let Some(m) = &marker {
                pairs.push(("part-number-marker", m));
            }
            let url = with_query(self.http.at(p, false)?, None, &pairs);
            let response = checked(
                self.http
                    .request(Method::GET, url, HeaderMap::new())?
                    .send()
                    .await,
            )
            .await?;
            let body = xml_body(response).await?;
            let doc = roxmltree::Document::parse(&body)?;
            let root = doc.root_element();
            // AWS documents `ListPartsResult`; moto 5.2 answers
            // `ListPartsResponse`. The contents are the same.
            if !matches!(
                root.tag_name().name(),
                "ListPartsResult" | "ListPartsResponse"
            ) {
                return Err(fail("invalid S3 part listing"));
            }
            for row in root
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "Part")
            {
                let number = child(row, "PartNumber")
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| fail("S3 part listing omitted a part number"))?;
                let etag = child(row, "ETag")
                    .ok_or_else(|| fail("S3 part listing omitted an ETag"))?
                    .to_owned();
                let size = child(row, "Size")
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| fail("S3 part listing omitted a size"))?;
                parts.push(Part { number, etag, size });
                if parts.len() as u64 > MAX_PARTS {
                    return Err(fail("S3 part listing exceeds 10000 parts"));
                }
            }
            match child(root, "IsTruncated") {
                Some("true") => {}
                Some("false") | None => return Ok(parts),
                _ => return Err(fail("S3 part listing has an invalid truncation flag")),
            }
            let next = child(root, "NextPartNumberMarker")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| fail("truncated S3 part listing omitted its marker"))?
                .to_owned();
            if marker.as_deref() == Some(next.as_str()) {
                return Err(fail("S3 part listing did not advance"));
            }
            marker = Some(next);
        }
        Err(fail("S3 part listing has too many pages"))
    }

    pub(super) async fn create_upload(&self, p: &str) -> Result<String, Error> {
        let url = with_query(self.http.at(p, false)?, Some("uploads"), &[]);
        let response = checked(
            self.http
                .request(Method::POST, url, HeaderMap::new())?
                .send()
                .await,
        )
        .await?;
        let body = xml_body(response).await?;
        let doc = roxmltree::Document::parse(&body)?;
        let root = doc.root_element();
        if root.tag_name().name() != "InitiateMultipartUploadResult" {
            return Err(fail("invalid S3 multipart initiation response"));
        }
        child(root, "UploadId")
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| fail("S3 multipart initiation omitted the upload id"))
    }

    /// Abort upload `id`. An upload already gone is not an error.
    pub(super) async fn abort_upload(&self, p: &str, id: &str) -> Result<(), Error> {
        let url = with_query(self.http.at(p, false)?, None, &[("uploadId", id)]);
        let response = self
            .http
            .request(Method::DELETE, url, HeaderMap::new())?
            .send()
            .await
            .map_err(http_error)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        checked(Ok(response)).await.map(drop)
    }

    /// Best effort, bounded: used on ways out that are already failing.
    async fn abort_quietly(&self, p: &str, id: &str) {
        match tokio::time::timeout(Duration::from_secs(10), self.abort_upload(p, id)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "could not abort an unfinished S3 upload"),
            Err(_) => tracing::warn!("timed out aborting an unfinished S3 upload"),
        }
    }

    /// Send part `n` of upload `id`, `len` bytes produced by `feed`.
    async fn send_part<F, Fut>(
        &self,
        p: &str,
        id: &str,
        n: u64,
        len: u64,
        feed: F,
    ) -> Result<String, Error>
    where
        F: FnOnce(tokio::sync::mpsc::Sender<Vec<u8>>) -> Fut,
        Fut: Future<Output = Result<(), Error>>,
    {
        let number = n.to_string();
        let url = with_query(
            self.http.at(p, false)?,
            None,
            &[("partNumber", &number), ("uploadId", id)],
        );
        let mut headers = HeaderMap::new();
        headers.insert("content-length", HeaderValue::from(len));
        let request = self.http.request(Method::PUT, url, headers)?;
        let response = checked(Ok(send_streamed(request, feed).await?)).await?;
        super::etag(response.headers())
    }

    /// Finish upload `id` with `parts`, under `condition` if any.
    ///
    /// S3 can answer 200 and then report a failure in the body, after
    /// whitespace it sent to keep the connection open, so the body decides.
    pub(super) async fn complete(
        &self,
        p: &str,
        id: &str,
        parts: &[(u64, String)],
        condition: Option<&Condition>,
    ) -> Result<Completed, Error> {
        let url = with_query(self.http.at(p, false)?, None, &[("uploadId", id)]);
        let mut body = String::from("<CompleteMultipartUpload>");
        for (n, tag) in parts {
            // ETags are quoted hex in practice; escape anyway, they are the
            // server's text going back into XML.
            let tag = tag
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            body.push_str(&format!(
                "<Part><PartNumber>{n}</PartNumber><ETag>{tag}</ETag></Part>"
            ));
        }
        body.push_str("</CompleteMultipartUpload>");
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/xml"));
        if let Some(condition) = condition {
            let (name, value) = condition.header()?;
            headers.insert(name, value);
        }
        let response = self
            .http
            .request(Method::POST, url, headers)?
            .body(body)
            .send()
            .await
            .map_err(http_error)?;
        if response.status() == StatusCode::PRECONDITION_FAILED {
            return Ok(Completed::Refused);
        }
        let response = checked(Ok(response)).await?;
        let text = xml_body(response).await?;
        let doc = roxmltree::Document::parse(text.trim_start())?;
        let root = doc.root_element();
        match root.tag_name().name() {
            "CompleteMultipartUploadResult" => Ok(Completed::Done),
            "Error" if child(root, "Code") == Some("PreconditionFailed") => Ok(Completed::Refused),
            // Not the body's text: it is the server's, and may echo anything.
            "Error" => Err(fail(
                "S3 reported a failure completing the multipart upload",
            )),
            _ => Err(fail("invalid S3 multipart completion response")),
        }
    }

    /// Upload `local` to the private staging key `stage` in parts, continuing
    /// an earlier attempt where its parts are provably these bytes.
    pub(super) async fn put_multipart(
        &self,
        local: &Path,
        stage: &str,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, Error> {
        if !stage.ends_with(".filepart") {
            return Err(fail("multipart staging is only for private staging names"));
        }
        let key = key_of(stage)?;
        let mut file = tokio::fs::File::open(local).await?;
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            return Err(fail("upload source is not a regular file"));
        }
        let plan = Plan::new(metadata.len(), self.limits.min_part)?;

        // What an earlier attempt left. A listing we are not allowed to make
        // is not a reason to refuse the upload, only to start it afresh.
        let found = match self.uploads_at(&key).await {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(error = %e, "could not list unfinished S3 uploads; starting afresh");
                Vec::new()
            }
        };
        let mut best: Option<(String, Vec<Part>)> = None;
        for id in &found {
            let parts = match self.parts_of(stage, id).await {
                Ok(parts) => usable_prefix(&plan, &parts),
                Err(e) => {
                    tracing::warn!(error = %e, "could not list an unfinished upload's parts");
                    Vec::new()
                }
            };
            if best.as_ref().is_none_or(|(_, b)| parts.len() > b.len()) {
                best = Some((id.clone(), parts));
            }
        }
        // No unfinished upload, but perhaps a finished stage: a commit that
        // failed after the stage was complete. Its ETag is the MD5 of the
        // part MD5s and the count, which the local file can be checked
        // against without sending a byte.
        let mut whole_stage = false;
        if found.is_empty() {
            if let Ok(head) = self.http.head(stage).await {
                whole_stage = super::content_length(&head).ok() == Some(plan.total)
                    && super::etag(&head)
                        .is_ok_and(|t| bare(&t).ends_with(&format!("-{}", plan.parts)));
            }
        }
        let claimed: u64 = if whole_stage {
            plan.total
        } else {
            best.as_ref()
                .map_or(0, |(_, parts)| parts.iter().map(|p| p.size).sum())
        };
        // The first report is not charged to the bandwidth cap (it is what
        // was already there), and every report until the claim is checked
        // repeats it, so checking costs nothing against the cap and can still
        // be cancelled. If the check falls short the count goes back down.
        if progress(claimed).is_break() {
            return Err(interrupted(stage, claimed));
        }

        if whole_stage {
            let mut digests = Vec::with_capacity(usize::try_from(plan.parts)?);
            for n in 1..=plan.parts {
                let (start, len) = plan.range(n);
                match md5_of(&mut file, start, len, progress, claimed).await? {
                    Some(d) => digests.extend_from_slice(&d),
                    None => return Err(interrupted(stage, claimed)),
                }
            }
            let expected = format!("{}-{}", hex(&Md5::digest(&digests)), plan.parts);
            let head = self.http.head(stage).await?;
            if bare(&super::etag(&head)?) == expected && super::content_length(&head)? == plan.total
            {
                tracing::info!(stage, "staged upload already complete; nothing to send");
                return Ok(Transferred {
                    total: plan.total,
                    resumed_from: plan.total,
                });
            }
            if progress(0).is_break() {
                return Err(interrupted(stage, 0));
            }
        }

        // Check the reusable prefix against the local bytes.
        let mut done_parts: Vec<(u64, String)> = Vec::new();
        let mut upload = None;
        if let Some((id, parts)) = best.take() {
            for part in &parts {
                let (start, len) = plan.range(part.number);
                let Some(digest) = md5_of(&mut file, start, len, progress, claimed).await? else {
                    return Err(interrupted(stage, claimed));
                };
                if bare(&part.etag) != hex(&digest) {
                    break;
                }
                done_parts.push((part.number, part.etag.clone()));
            }
            // An upload with nothing reusable is aborted with the others.
            if !done_parts.is_empty() {
                upload = Some(id);
            }
        }
        // Every other unfinished upload at this private key is a superseded
        // attempt of ours. Left alone it is storage billed and never shown.
        for id in &found {
            if upload.as_ref() != Some(id) {
                self.abort_quietly(stage, id).await;
            }
        }
        // Reused parts only mean anything inside the upload that holds them.
        if upload.is_none() {
            done_parts.clear();
        }
        let resumed = done_parts
            .iter()
            .map(|(n, _)| plan.range(*n).1)
            .sum::<u64>();
        if resumed != claimed && progress(resumed).is_break() {
            return Err(interrupted(stage, resumed));
        }
        let id = match upload {
            Some(id) => {
                tracing::info!(stage, resumed, "resuming a multipart upload");
                id
            }
            None => self.create_upload(stage).await?,
        };

        let mut done = resumed;
        for n in (done_parts.len() as u64 + 1)..=plan.parts {
            let (start, len) = plan.range(n);
            file.seek(std::io::SeekFrom::Start(start)).await?;
            let file = &mut file;
            let progress = &mut *progress;
            let before = done;
            let etag = self
                .send_part(stage, &id, n, len, move |tx| async move {
                    let mut sent = 0u64;
                    while sent < len {
                        let want = usize::try_from((len - sent).min(CHUNK as u64))?;
                        let mut buf = vec![0; want];
                        let got = file.read(&mut buf).await?;
                        if got == 0 {
                            return Err(fail("upload source shrank while reading"));
                        }
                        buf.truncate(got);
                        sent += got as u64;
                        tx.send(buf)
                            .await
                            .map_err(|_| fail("S3 stopped accepting part bytes"))?;
                        if progress(before + sent).is_break() {
                            return Err(interrupted(stage, before + sent));
                        }
                    }
                    Ok(())
                })
                .await?;
            done += len;
            done_parts.push((n, etag));
        }
        // A file that grew since its size was read would leave bytes behind.
        let mut probe = [0u8; 1];
        file.seek(std::io::SeekFrom::Start(plan.total)).await?;
        if file.read(&mut probe).await? != 0 {
            return Err(fail("upload source grew while reading"));
        }
        if self.complete(stage, &id, &done_parts, None).await? != Completed::Done {
            return Err(fail("S3 refused to complete an unconditional upload"));
        }
        let actual = super::content_length(&self.http.head(stage).await?)?;
        if actual != plan.total {
            return Err(Box::new(TransportError::Verify {
                path: stage.into(),
                expected: plan.total,
                actual,
            }));
        }
        Ok(Transferred {
            total: plan.total,
            resumed_from: resumed,
        })
    }

    /// Relay `from` (`total` bytes at version `tag`) into `to` in parts, and
    /// complete only if `to` still satisfies `condition`. Not resumable: an
    /// unfinished upload at a user's key is aborted, never left for later.
    pub(super) async fn copy_multipart(
        &self,
        from: &str,
        to: &str,
        total: u64,
        tag: &str,
        condition: &Condition,
        progress: &mut Progress<'_>,
    ) -> Result<(), Error> {
        self.ensure_complete_condition(to, condition).await?;
        let plan = Plan::new(total, self.limits.min_part)?;
        let id = self.create_upload(to).await?;
        let outcome: Result<(), Error> = async {
            let mut parts = Vec::with_capacity(usize::try_from(plan.parts)?);
            let mut done = 0u64;
            for n in 1..=plan.parts {
                let (start, len) = plan.range(n);
                let end = start + len - 1;
                let mut headers = HeaderMap::new();
                headers.insert("if-match", HeaderValue::from_str(tag)?);
                headers.insert(
                    "range",
                    HeaderValue::from_str(&format!("bytes={start}-{end}"))?,
                );
                let get = checked(
                    self.http
                        .request(Method::GET, self.http.at(from, false)?, headers)?
                        .send()
                        .await,
                )
                .await?;
                // A server that ignored the range would send the whole object
                // as this part; one that ignored the condition, another one.
                let range = get
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if get.status() != StatusCode::PARTIAL_CONTENT
                    || range != format!("bytes {start}-{end}/{total}")
                    || super::content_length(get.headers())? != len
                    || super::etag(get.headers())? != tag
                {
                    return Err(fail("S3 source changed or ignored the requested range"));
                }
                let progress = &mut *progress;
                let before = done;
                let etag = self
                    .send_part(to, &id, n, len, move |tx| async move {
                        let mut get = get;
                        let mut sent = 0u64;
                        while let Some(chunk) = get.chunk().await.map_err(http_error)? {
                            for chunk in chunk.chunks(CHUNK) {
                                sent += chunk.len() as u64;
                                if sent > len {
                                    return Err(fail("S3 source sent more than the range"));
                                }
                                // One read plus one write across the capped
                                // host's link, as for a single-PUT relay.
                                if progress((before + sent).saturating_mul(2)).is_break() {
                                    return Err(interrupted(to, before + sent));
                                }
                                tx.send(chunk.to_vec())
                                    .await
                                    .map_err(|_| fail("S3 commit stopped accepting bytes"))?;
                            }
                        }
                        if sent != len {
                            return Err(fail("S3 source sent less than the range"));
                        }
                        Ok(())
                    })
                    .await?;
                done += len;
                parts.push((n, etag));
            }
            match self.complete(to, &id, &parts, Some(condition)).await? {
                Completed::Done => {}
                Completed::Refused => {
                    return Err(Box::new(match condition {
                        Condition::Matches(_) => TransportError::Changed { path: to.into() },
                        Condition::Absent => TransportError::Exists { path: to.into() },
                    }))
                }
            }
            let actual = super::content_length(&self.http.head(to).await?)?;
            if actual != total {
                return Err(Box::new(TransportError::Verify {
                    path: to.into(),
                    expected: total,
                    actual,
                }));
            }
            Ok(())
        }
        .await;
        if outcome.is_err() {
            // Completed or not, aborting is right: a finished upload answers
            // 404, which is fine, and an unfinished one must not linger.
            self.abort_quietly(to, &id).await;
        }
        outcome
    }

    /// Make sure CompleteMultipartUpload honors `condition`'s kind, using a
    /// private random probe beside `near`. Checked once per connection and
    /// kind; a server that ignores it refuses before a user key is touched.
    async fn ensure_complete_condition(
        &self,
        near: &str,
        condition: &Condition,
    ) -> Result<(), Error> {
        let slot = usize::from(matches!(condition, Condition::Matches(_)));
        if let Some(known) = self
            .complete_conditions
            .lock()
            .map_err(|_| fail("poisoned"))?[slot]
        {
            return if known {
                Ok(())
            } else {
                Err(Box::new(Unsupported(
                    "S3 server does not enforce conditions when completing large uploads; nothing was changed",
                )))
            };
        }
        let probe = self.probe_name(near).await?;
        // The object the conditions are tested against.
        checked(
            self.http
                .request(Method::PUT, self.http.at(&probe, false)?, HeaderMap::new())?
                .body("owlery multipart capability probe")
                .send()
                .await,
        )
        .await?;
        let tested = Condition::Matches("\"owlery-deliberately-wrong-etag\"".into());
        let test = if slot == 0 {
            &Condition::Absent
        } else {
            &tested
        };
        let outcome: Result<bool, Error> = async {
            let id = self.create_upload(&probe).await?;
            let result: Result<bool, Error> = async {
                let etag = self
                    .send_part(&probe, &id, 1, 1, |tx| async move {
                        tx.send(b"x".to_vec())
                            .await
                            .map_err(|_| fail("S3 stopped accepting the probe part"))
                    })
                    .await?;
                Ok(self.complete(&probe, &id, &[(1, etag)], Some(test)).await?
                    == Completed::Refused)
            }
            .await;
            self.abort_quietly(&probe, &id).await;
            result
        }
        .await;
        let cleanup = checked(
            self.http
                .request(
                    Method::DELETE,
                    self.http.at(&probe, false)?,
                    HeaderMap::new(),
                )?
                .send()
                .await,
        )
        .await;
        // A probe the server could not run (an error, not an answer) is not
        // remembered: it says nothing about the server's conditions.
        let enforced = outcome?;
        cleanup?;
        self.complete_conditions
            .lock()
            .map_err(|_| fail("poisoned"))?[slot] = Some(enforced);
        if enforced {
            Ok(())
        } else {
            Err(Box::new(Unsupported(
                "S3 server does not enforce conditions when completing large uploads; nothing was changed",
            )))
        }
    }

    #[cfg(test)]
    pub(super) async fn ensure_complete_condition_for_tests(
        &self,
        near: &str,
        condition: &Condition,
    ) -> Result<(), Error> {
        self.ensure_complete_condition(near, condition).await
    }

    /// Abort every unfinished upload at the private staging key `staged`.
    pub(super) async fn discard_unfinished(&self, staged: &str) -> Result<(), Error> {
        if !staged.ends_with(".filepart") {
            return Err(fail("only private staging names are discarded"));
        }
        let key = key_of(staged)?;
        for id in self.uploads_at(&key).await? {
            self.abort_upload(staged, &id).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(number: u64, size: u64) -> Part {
        Part {
            number,
            etag: "\"x\"".into(),
            size,
        }
    }

    #[test]
    fn plans_keep_to_the_minimum_part_and_the_part_ceiling() {
        let small = Plan::new(20 * MIB + 1, 8 * MIB).unwrap();
        assert_eq!((small.part_size, small.parts), (8 * MIB, 3));
        assert_eq!(small.range(3), (16 * MIB, 4 * MIB + 1));
        // 5 TiB in 10,000 parts needs parts of 525 MiB (rounded to MiB).
        let huge = Plan::new(MAX_OBJECT, 8 * MIB).unwrap();
        assert!(huge.parts <= MAX_PARTS);
        assert_eq!(huge.part_size % MIB, 0);
        assert_eq!(
            huge.range(huge.parts).0 + huge.range(huge.parts).1,
            MAX_OBJECT
        );
        assert!(Plan::new(MAX_OBJECT + 1, 8 * MIB).is_err());
        assert!(Plan::new(0, 8 * MIB).is_err());
        // Exactly on a boundary: no empty last part.
        let even = Plan::new(16 * MIB, 8 * MIB).unwrap();
        assert_eq!((even.parts, even.range(2).1), (2, 8 * MIB));
    }

    #[test]
    fn only_a_contiguous_correctly_sized_prefix_is_reusable() {
        let plan = Plan::new(20 * MIB, 8 * MIB).unwrap();
        // Out of order on the wire is fine; a gap ends the prefix.
        let parts = [part(2, 8 * MIB), part(1, 8 * MIB), part(4, 8 * MIB)];
        assert_eq!(usable_prefix(&plan, &parts).len(), 2);
        // A part cut to a different size belongs to a different plan.
        assert!(usable_prefix(&plan, &[part(1, 5 * MIB)]).is_empty());
        // Nothing past the plan's last part, and the short last part counts.
        let all = [part(1, 8 * MIB), part(2, 8 * MIB), part(3, 4 * MIB)];
        assert_eq!(usable_prefix(&plan, &all).len(), 3);
        let longer = [part(1, 8 * MIB), part(2, 8 * MIB), part(3, 8 * MIB)];
        assert_eq!(usable_prefix(&plan, &longer).len(), 2);
        assert!(usable_prefix(&plan, &[part(2, 8 * MIB)]).is_empty());
    }

    #[test]
    fn subresource_flags_carry_no_value() {
        let url = Url::parse("https://h/b/k").unwrap();
        assert_eq!(
            with_query(url.clone(), Some("uploads"), &[]).as_str(),
            "https://h/b/k?uploads"
        );
        assert_eq!(
            with_query(url, Some("uploads"), &[("prefix", "a b+")]).as_str(),
            "https://h/b/k?uploads&prefix=a+b%2B"
        );
    }
}
