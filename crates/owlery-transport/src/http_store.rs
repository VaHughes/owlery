// SPDX-License-Identifier: GPL-3.0-or-later
//! HTTP storage with bounded streaming and explicit filesystem limits.
//! Redirects are never followed (credentials must stay at the chosen origin).
//! WebDAV collection DELETE is deliberately unavailable: RFC4918 mandates
//! recursive deletion, and a prior listing cannot close the race with writers.
use crate::{
    listing_order, verify::Identity, Entry, Progress, RemoteVersion, S3Address, Transferred,
    Transport, TransportError, WebDavAddress,
};
use futures::StreamExt;
use hmac::{Hmac, Mac};
use reqwest::{
    header::{HeaderMap, HeaderValue},
    Client, Method, RequestBuilder, Response, StatusCode,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

mod dav_resume;
mod s3_multipart;
pub use s3_multipart::Limits as S3Limits;

type Error = Box<dyn std::error::Error + Send + Sync>;
const MAX_LIST_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;
const MAX_OBJECT: u64 = 5 * 1024 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;

/// Status codes are classified without displaying an untrusted response body,
/// which may echo credentials, signed URLs, HTML, or server internals.
#[derive(Debug, thiserror::Error)]
#[error("HTTP server returned status {0}")]
pub(crate) struct HttpStatus(pub u16);
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Unsupported(pub &'static str);
fn fail(message: &'static str) -> Error {
    message.into()
}
fn transfer(path: &str, source: impl Into<Error>) -> TransportError {
    TransportError::Transfer {
        path: path.into(),
        source: source.into(),
    }
}
fn http_error(e: reqwest::Error) -> Error {
    Box::new(e.without_url())
}
fn client() -> Result<Client, Error> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(http_error)
}
async fn checked(response: Result<Response, reqwest::Error>) -> Result<Response, Error> {
    let response = response.map_err(http_error)?;
    if !response.status().is_success() {
        return Err(Box::new(HttpStatus(response.status().as_u16())));
    }
    Ok(response)
}
async fn xml_body(mut response: Response) -> Result<String, Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(http_error)? {
        if body.len().saturating_add(chunk.len()) > MAX_LIST_BYTES {
            return Err(fail(
                "server listing exceeds 16 MiB; refusing a partial listing",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8(body)?)
}
/// Paths are literal UTF-8 names, not URLs. Reject instead of silently
/// normalizing dot/empty components: object stores can contain both spellings.
fn path(path: &str) -> Result<String, Error> {
    if path == "." || path == "/" || path.is_empty() {
        return Ok("/".into());
    }
    if path.chars().any(char::is_control) || path.contains('\\') {
        return Err(fail("invalid remote path"));
    }
    let p = path.trim_start_matches('/').trim_end_matches('/');
    if p.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
        return Err(fail("remote paths may not contain empty or dot components"));
    }
    Ok(format!("/{p}"))
}
fn url_at(root: &Url, p: &str, directory: bool) -> Result<Url, Error> {
    let p = path(p)?;
    let mut url = root.clone();
    let suffix = p
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(encode)
        .collect::<Vec<_>>()
        .join("/");
    let mut encoded = root.path().trim_end_matches('/').to_owned();
    if !suffix.is_empty() {
        encoded.push('/');
        encoded.push_str(&suffix);
    }
    if directory || encoded.is_empty() {
        encoded.push('/');
    }
    url.set_path(&encoded);
    Ok(url)
}
fn child<'a>(node: roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == name)
        .and_then(|n| n.text())
}
fn etag(headers: &HeaderMap) -> Result<String, Error> {
    // A list supplied as one value (or several fields) would turn a
    // single-version guard into an If-Match accepting other versions.
    let mut tags = headers.get_all("etag").iter();
    let value = tags.next().and_then(|v| v.to_str().ok());
    if let Some(tag) = value {
        if tags.next().is_none()
            && tag
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .is_some_and(|opaque| {
                    opaque
                        .bytes()
                        .all(|b| b == b'!' || (0x23..=0x7e).contains(&b))
                })
        {
            return Ok(tag.to_owned());
        }
    }
    Err(fail(
        "server did not provide a single strong ETag; safe transfer is unavailable",
    ))
}

fn delete_error(path: &str, source: Error) -> TransportError {
    if source
        .downcast_ref::<HttpStatus>()
        .is_some_and(|s| s.0 == 412)
    {
        return TransportError::Changed { path: path.into() };
    }
    match source.downcast::<TransportError>() {
        Ok(error) => *error,
        Err(source) => TransportError::Remove {
            path: path.into(),
            source,
        },
    }
}

/// How long Apache keeps a just-written file's ETag weak, plus a margin.
const JUST_WRITTEN: Duration = Duration::from_millis(1100);
fn weak_tag(tag: Option<&str>) -> bool {
    tag.is_some_and(|t| t.trim_start().starts_with("W/"))
}
fn dav_etag(tag: Option<&str>) -> Result<String, Error> {
    let tag = tag.ok_or_else(|| fail("WebDAV omitted an entity tag"))?;
    if tag.starts_with("W/") || tag.is_empty() || !tag.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(fail("WebDAV requires a strong entity tag"));
    }
    // WsgiDAV returns the opaque tag without HTTP quotes in XML. It is only
    // accepted when HEAD independently confirms the exact quoted ETag.
    if tag.starts_with('"') && tag.ends_with('"') {
        Ok(tag.into())
    } else if !tag.contains('"') {
        Ok(format!("\"{tag}\""))
    } else {
        Err(fail("invalid WebDAV entity tag"))
    }
}
fn content_length(headers: &HeaderMap) -> Result<u64, Error> {
    headers
        .get("content-length")
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| fail("server omitted a valid Content-Length"))
}

// Unguarded replacements are only for private staging paths and the
// transport's standalone upload API. A daemon commit always has either a
// free-name condition or the version it previously checked.
#[derive(Clone, Copy)]
enum Overwrite<'a> {
    No,
    Current,
    Verified(&'a RemoteVersion),
}

impl<'a> Overwrite<'a> {
    fn guarded(version: Option<&'a RemoteVersion>) -> Self {
        version.map_or(Self::No, Self::Verified)
    }

    fn refused(self, path: &str) -> TransportError {
        if self.verified().is_some() {
            TransportError::Changed { path: path.into() }
        } else {
            TransportError::Exists { path: path.into() }
        }
    }

    fn verified(self) -> Option<&'a RemoteVersion> {
        match self {
            Self::Verified(version) => Some(version),
            Self::No | Self::Current => None,
        }
    }
}

impl From<bool> for Overwrite<'_> {
    fn from(replace: bool) -> Self {
        if replace {
            Self::Current
        } else {
            Self::No
        }
    }
}

fn version(headers: &HeaderMap) -> Result<RemoteVersion, Error> {
    Ok(RemoteVersion {
        length: content_length(headers)?,
        identity: Identity::EntityTag(etag(headers)?),
    })
}

// Check again, then send the same condition on the mutation. A successful
// fresh HEAD alone would authorize deleting an intervening writer's file.
fn checked_tag(
    p: &str,
    headers: &HeaderMap,
    previous: Option<&RemoteVersion>,
) -> Result<String, Error> {
    if let Some(expected) = previous {
        if version(headers)? != *expected {
            return Err(Box::new(TransportError::Changed { path: p.into() }));
        }
    }
    etag(headers)
}

struct Http {
    client: Client,
    root: Url,
    auth: Auth,
}
enum Auth {
    Dav {
        user: String,
        password: String,
    },
    S3 {
        access_key: String,
        secret: String,
        region: String,
    },
}
impl Http {
    fn request(
        &self,
        method: Method,
        url: Url,
        headers: HeaderMap,
    ) -> Result<RequestBuilder, Error> {
        let builder = self.client.request(method.clone(), url.clone());
        match &self.auth {
            Auth::Dav { user, password } => {
                Ok(builder.headers(headers).basic_auth(user, Some(password)))
            }
            Auth::S3 {
                access_key,
                secret,
                region,
            } => {
                let now = time::OffsetDateTime::now_utc();
                let date = now.format(&time::format_description::parse_borrowed::<2>(
                    "[year][month][day]T[hour][minute][second]Z",
                )?)?;
                let headers = sign(&method, &url, headers, access_key, secret, region, &date)?;
                Ok(builder.headers(headers))
            }
        }
    }
    fn at(&self, p: &str, directory: bool) -> Result<Url, Error> {
        url_at(&self.root, p, directory)
    }
    /// HEAD, asked once more after [`JUST_WRITTEN`] if the answer carries a
    /// weak ETag.
    ///
    /// Apache marks a file's ETag weak for the first second after it changes
    /// (its own clock cannot yet promise a second write would change the
    /// tag), and every guarded operation here needs a strong one. Without the
    /// second look, downloading or replacing a file on Apache within a second
    /// of writing it — an upload and then opening it, say — fails. Still
    /// weak afterwards is the server's real answer, and is refused as before.
    async fn head(&self, p: &str) -> Result<HeaderMap, Error> {
        let mut headers = self.head_once(p).await?;
        if weak_tag(headers.get("etag").and_then(|v| v.to_str().ok())) {
            tokio::time::sleep(JUST_WRITTEN).await;
            headers = self.head_once(p).await?;
        }
        Ok(headers)
    }
    async fn head_once(&self, p: &str) -> Result<HeaderMap, Error> {
        let response = checked(
            self.request(Method::HEAD, self.at(p, false)?, HeaderMap::new())?
                .send()
                .await,
        )
        .await?;
        Ok(response.headers().clone())
    }
    async fn read_checked(
        &self,
        remote: &str,
        check: crate::ReadCheck<'_>,
        length: u64,
        progress: &mut Progress<'_>,
    ) -> Result<Option<RemoteVersion>, TransportError> {
        // Match a single version even when a writer changes the object
        // between the last body chunk and the final check.
        let compare = async {
            let before = self.head(remote).await?;
            let tag = etag(&before)?;
            if content_length(&before)? != length {
                return Ok(None);
            }
            let mut headers = HeaderMap::new();
            headers.insert("if-match", HeaderValue::from_str(&tag)?);
            let response = checked(
                self.request(Method::GET, self.at(remote, false)?, headers)?
                    .send()
                    .await,
            )
            .await?;
            if response.status() != StatusCode::OK || etag(response.headers())? != tag {
                return Ok(None);
            }
            let body = response
                .bytes_stream()
                .map(|chunk| chunk.map_err(|error| std::io::Error::other(error.without_url())));
            let reader = tokio_util::io::StreamReader::new(body);
            if !crate::verify::read(remote, reader, check, length, progress).await? {
                return Ok(None);
            }
            let after = self.head(remote).await?;
            let checked = version(&before)?;
            Ok((version(&after)? == checked).then_some(checked))
        };
        compare
            .await
            .map_err(|e: Error| match e.downcast::<TransportError>() {
                Ok(e) => *e,
                Err(e) => transfer(remote, e),
            })
    }

    async fn download(
        &self,
        remote: &str,
        local: &Path,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        self.download_inner(remote, local, progress)
            .await
            .map_err(|e| match e.downcast::<TransportError>() {
                Ok(e) => *e,
                Err(e) => transfer(remote, e),
            })
    }
    async fn download_inner(
        &self,
        remote: &str,
        local: &Path,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, Error> {
        let headers = self.head(remote).await?;
        let total = content_length(&headers)?;
        let tag = etag(&headers)?;
        let mut staging = local.as_os_str().to_owned();
        staging.push(".filepart");
        let staging = std::path::PathBuf::from(staging);
        let mut identity = staging.as_os_str().to_owned();
        identity.push(".http-etag");
        let identity = std::path::PathBuf::from(identity);
        let part_len = crate::staging::length(&staging).await?;
        let key = format!("{}\n{}\n{}", self.at(remote, false)?, tag, total);
        let offset = if part_len <= total && crate::staging::matches(&identity, &key).await? {
            part_len
        } else {
            0
        };
        let mut headers = HeaderMap::new();
        headers.insert("if-match", HeaderValue::from_str(&tag)?);
        if offset > 0 && offset < total {
            headers.insert("range", HeaderValue::from_str(&format!("bytes={offset}-"))?);
        }
        // Always make a conditional request, even a complete partial file must
        // not be promoted after the source changed.
        let mut response = checked(
            self.request(Method::GET, self.at(remote, false)?, headers)?
                .send()
                .await,
        )
        .await?;
        let resumed = if offset > 0 && response.status() == StatusCode::PARTIAL_CONTENT {
            let range = response
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| fail("range response omitted Content-Range"))?;
            if range != format!("bytes {offset}-{}/{total}", total.saturating_sub(1)) {
                return Err(fail("server returned a different byte range"));
            }
            offset
        } else if response.status() == StatusCode::OK {
            0
        } else {
            return Err(fail("unexpected download response"));
        };
        if etag(response.headers())? != tag {
            return Err(fail("source changed before download"));
        }
        let mut file = crate::staging::open(&staging, resumed).await?;
        let mut identity_file = crate::staging::open(&identity, 0).await?;
        identity_file.write_all(key.as_bytes()).await?;
        identity_file.sync_all().await?;
        drop(identity_file);
        let mut done = resumed;
        if progress(done).is_break() {
            return Err(Box::new(TransportError::Interrupted {
                path: remote.into(),
                bytes_done: done,
            }));
        }
        // The flush is on the way *out*, once, rather than at each `return`.
        //
        // It used to be at one of them — the cancelled-by-the-user path — and
        // not at the two `Verify` returns, so a download that came up short
        // left a `.filepart` holding whatever had happened to reach the disk
        // rather than what had actually arrived. A `tokio::fs::File` buffers,
        // and dropping one flushes on a background task: a promise about the
        // file that is true eventually and false when somebody looks. CI looked
        // (2026-09-16) and read an empty file where the test expected `abc`.
        //
        // That `.filepart` is not scratch. It is the record of what arrived,
        // it is what the user is told was kept, and its length is the offset a
        // later resume asks the server to continue from. Every way out of this
        // loop has to leave it true.
        let outcome = async {
            while let Some(chunk) = response.chunk().await.map_err(http_error)? {
                done = done
                    .checked_add(chunk.len() as u64)
                    .ok_or_else(|| fail("download length overflow"))?;
                if done > total {
                    return Err(Box::new(TransportError::Verify {
                        path: remote.into(),
                        expected: total,
                        actual: done,
                    }) as Error);
                }
                file.write_all(&chunk).await?;
                if progress(done).is_break() {
                    return Err(Box::new(TransportError::Interrupted {
                        path: remote.into(),
                        bytes_done: done,
                    }) as Error);
                }
            }
            if done != total {
                return Err(Box::new(TransportError::Verify {
                    path: remote.into(),
                    expected: total,
                    actual: done,
                }) as Error);
            }
            Ok(())
        }
        .await;
        // The transfer's own error wins: a flush that also failed is the less
        // interesting half of "the download did not work", and reporting it
        // instead would bury the reason.
        let flushed = file.flush().await;
        outcome?;
        flushed?;
        file.sync_all().await?;
        // Conditional GET protects bytes; an ETag recheck avoids presenting a
        // completed stale version as current when another writer changed it.
        if etag(&self.head(remote).await?)? != tag {
            return Err(fail(
                "source changed while downloading; staged copy was kept",
            ));
        }
        let actual = crate::staging::checked_len(&file, &staging).await?;
        if actual != total {
            return Err(Box::new(TransportError::Verify {
                path: remote.into(),
                expected: total,
                actual,
            }));
        }
        tokio::fs::rename(&staging, local).await?;
        let _ = tokio::fs::remove_file(identity).await;
        Ok(Transferred {
            total,
            resumed_from: resumed,
        })
    }
    /// One streaming PUT. `cap` is the protocol's own ceiling, where it has
    /// one (S3's 5 GiB); WebDAV servers enforce their own.
    async fn put_file(
        &self,
        local: &Path,
        remote: &str,
        cap: Option<u64>,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        let result: Result<Transferred, Error> = async {
            let mut file = tokio::fs::File::open(local).await?;
            let metadata = file.metadata().await?;
            if !metadata.is_file() {
                return Err(fail("upload source is not a regular file"));
            }
            let total = metadata.len();
            if cap.is_some_and(|cap| total > cap) {
                return Err(Box::new(Unsupported("a single S3 PUT is limited to 5 GiB")) as Error);
            }
            let mut headers = HeaderMap::new();
            headers.insert("content-length", HeaderValue::from(total));
            let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
            let stream = futures::stream::unfold(rx, |mut rx| async {
                rx.recv()
                    .await
                    .map(|bytes| (Ok::<_, std::io::Error>(bytes), rx))
            });
            let request = self
                .request(Method::PUT, self.at(remote, false)?, headers)?
                .body(reqwest::Body::wrap_stream(stream));
            let send = request.send();
            tokio::pin!(send);
            let feed = async {
                let mut done = 0;
                if progress(0).is_break() {
                    return Err(Box::new(TransportError::Interrupted {
                        path: remote.into(),
                        bytes_done: 0,
                    }) as Error);
                }
                loop {
                    let mut buf = vec![0; CHUNK];
                    let n = file.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    buf.truncate(n);
                    done += n as u64;
                    if done > total {
                        return Err(fail("upload source grew while reading"));
                    }
                    tx.send(buf)
                        .await
                        .map_err(|_| fail("HTTP upload stopped accepting bytes"))?;
                    if progress(done).is_break() {
                        return Err(Box::new(TransportError::Interrupted {
                            path: remote.into(),
                            bytes_done: done,
                        }) as Error);
                    }
                }
                drop(tx);
                if done != total {
                    return Err(fail("upload source shrank while reading"));
                }
                Ok(())
            };
            tokio::pin!(feed);
            // Poll both halves together; dropping them on interruption closes
            // the body and request immediately, with no detached transfer.
            tokio::select! {
                result = &mut send => { checked(result).await?; feed.await?; }
                result = &mut feed => { result?; checked(send.await).await?; }
            }
            let actual = content_length(&self.head(remote).await?)?;
            if actual != total {
                return Err(Box::new(TransportError::Verify {
                    path: remote.into(),
                    expected: total,
                    actual,
                }) as Error);
            }
            Ok(Transferred {
                total,
                resumed_from: 0,
            })
        }
        .await;
        result.map_err(|e| match e.downcast::<TransportError>() {
            Ok(e) => *e,
            Err(e) => transfer(remote, e),
        })
    }
}

/// AWS Signature V4 signs exact encoded URI and sorted encoded query. No
/// credentials enter URLs; every request signs the Host chosen by the user.
fn sign(
    method: &Method,
    url: &Url,
    mut headers: HeaderMap,
    access: &str,
    secret: &str,
    region: &str,
    date: &str,
) -> Result<HeaderMap, Error> {
    let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
    headers.insert("host", HeaderValue::from_str(host)?);
    headers.insert("x-amz-date", HeaderValue::from_str(date)?);
    headers.insert(
        "x-amz-content-sha256",
        HeaderValue::from_static("UNSIGNED-PAYLOAD"),
    );
    let mut ordered = BTreeMap::new();
    for (k, v) in &headers {
        ordered.insert(
            k.as_str(),
            v.to_str()?.split_whitespace().collect::<Vec<_>>().join(" "),
        );
    }
    let names = ordered.keys().copied().collect::<Vec<_>>().join(";");
    let canonical_headers = ordered
        .iter()
        .map(|(k, v)| format!("{k}:{v}\n"))
        .collect::<String>();
    let mut query = url
        .query_pairs()
        .map(|(k, v)| (encode(&k), encode(&v)))
        .collect::<Vec<_>>();
    query.sort();
    let query = query
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let canonical = format!(
        "{}\n{}\n{}\n{}\n{}\nUNSIGNED-PAYLOAD",
        method,
        url.path(),
        query,
        canonical_headers,
        names
    );
    let day = date.get(..8).ok_or_else(|| fail("invalid signing date"))?;
    let scope = format!("{day}/{region}/s3/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let key = mac(format!("AWS4{secret}").as_bytes(), day.as_bytes());
    let key = mac(&key, region.as_bytes());
    let key = mac(&key, b"s3");
    let key = mac(&key, b"aws4_request");
    let signature = hex(&mac(&key, to_sign.as_bytes()));
    let value = format!("AWS4-HMAC-SHA256 Credential={access}/{scope}, SignedHeaders={names}, Signature={signature}");
    let mut value = HeaderValue::from_str(&value)?;
    value.set_sensitive(true);
    headers.insert("authorization", value);
    Ok(headers)
}
fn mac(key: &[u8], input: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC supports every key length");
    mac.update(input);
    mac.finalize().into_bytes().to_vec()
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// A private random name beside `near`, for capability probes.
async fn probe_name(near: &str) -> Result<String, Error> {
    let mut random = [0u8; 16];
    tokio::fs::File::open("/dev/urandom")
        .await?
        .read_exact(&mut random)
        .await?;
    let near = path(near)?;
    let parent = near.rsplit_once('/').map(|p| p.0).unwrap_or("");
    Ok(format!("{parent}/.owlery-probe-{}", hex(&random)))
}

pub struct WebDav {
    http: Http,
    /// Whether this server applies ranged PUTs exactly, once probed. See
    /// `dav_resume`.
    partial_put: std::sync::Mutex<Option<bool>>,
    records: dav_resume::Records,
}
pub struct S3 {
    http: Http,
    conditionals: std::sync::atomic::AtomicBool,
    limits: s3_multipart::Limits,
    /// Whether CompleteMultipartUpload honors `If-None-Match` (0) and
    /// `If-Match` (1), once probed. See `s3_multipart`.
    complete_conditions: std::sync::Mutex<[Option<bool>; 2]>,
}
impl WebDav {
    pub async fn connect(address: &WebDavAddress, password: &str) -> Result<Self, TransportError> {
        Self::open(address, password, false).await
    }
    pub async fn connect_plaintext(
        address: &WebDavAddress,
        password: &str,
        warning: crate::PlaintextWarning,
    ) -> Result<Self, TransportError> {
        if warning.host() != address.endpoint {
            return Err(TransportError::Connect {
                host: address.render(),
                source: fail("plaintext consent was for a different endpoint"),
            });
        }
        Self::open(address, password, true).await
    }
    async fn open(
        address: &WebDavAddress,
        password: &str,
        plaintext: bool,
    ) -> Result<Self, TransportError> {
        let result: Result<Self, Error> = async {
            // Reparse public fields; callers cannot bypass URL validation by
            // constructing a target directly.
            let validated = WebDavAddress::parse(&address.render())?
                .ok_or_else(|| fail("invalid WebDAV target"))?;
            if validated != *address {
                return Err(fail("WebDAV endpoint is not canonical"));
            }
            let root = Url::parse(&address.endpoint)?;
            if root.scheme() == "http" && !plaintext && !loopback(&root) {
                return Err(fail("unencrypted WebDAV requires explicit consent"));
            }
            let this = Self {
                partial_put: std::sync::Mutex::new(None),
                records: dav_resume::Records::default_dir(),
                http: Http {
                    client: client()?,
                    root,
                    auth: Auth::Dav {
                        user: address.user.clone(),
                        password: password.into(),
                    },
                },
            };
            this.properties("/", false).await?;
            Ok(this)
        }
        .await;
        result.map_err(|source| TransportError::Connect {
            host: address.render(),
            source,
        })
    }
    /// Keep resume records in `dir` instead of Owlery's state directory.
    /// For tests, which must not write to the user's.
    #[doc(hidden)]
    pub fn set_resume_dir(&mut self, dir: std::path::PathBuf) {
        self.records = dav_resume::Records::at(dir);
    }
    /// Whether ranged uploads can be trusted on this server, probed once
    /// beside `near`. A probe that cannot run counts as no: the upload then
    /// goes as one PUT, which is how every upload went before.
    async fn partial_put(&self, near: &str) -> bool {
        if let Some(known) = *self.partial_put.lock().unwrap_or_else(|e| e.into_inner()) {
            return known;
        }
        let works = match probe_name(near).await {
            Ok(probe) => match self.http.partial_put_works(&probe).await {
                Ok(works) => works,
                Err(e) => {
                    tracing::warn!(error = %e, "could not test ranged WebDAV uploads; using single PUTs");
                    false
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, "could not name a WebDAV probe; using single PUTs");
                false
            }
        };
        tracing::info!(works, "WebDAV ranged uploads probed");
        *self.partial_put.lock().unwrap_or_else(|e| e.into_inner()) = Some(works);
        works
    }
    /// One entry's properties, asked again once after [`JUST_WRITTEN`] if its
    /// entity tag is weak — the same Apache second as [`Http::head`].
    async fn entry(&self, p: &str) -> Result<Vec<DavEntry>, Error> {
        let rows = self.properties(p, false).await?;
        if rows.iter().any(|r| weak_tag(r.tag.as_deref())) {
            tokio::time::sleep(JUST_WRITTEN).await;
            return self.properties(p, false).await;
        }
        Ok(rows)
    }
    async fn properties(&self, p: &str, children: bool) -> Result<Vec<DavEntry>, Error> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "depth",
            HeaderValue::from_static(if children { "1" } else { "0" }),
        );
        headers.insert(
            "content-type",
            HeaderValue::from_static("application/xml; charset=utf-8"),
        );
        let response = checked(self.http.request(Method::from_bytes(b"PROPFIND")?, self.http.at(p, children || p == "/")?, headers)?.body("<?xml version=\"1.0\"?><d:propfind xmlns:d=\"DAV:\"><d:prop><d:resourcetype/><d:getcontentlength/><d:getlastmodified/><d:getetag/></d:prop></d:propfind>").send().await).await?;
        if response.status() != StatusCode::MULTI_STATUS {
            return Err(fail(
                "WebDAV PROPFIND did not return a multistatus response",
            ));
        }
        parse_dav(&xml_body(response).await?, &self.http.root, p)
    }
    async fn delete(
        &self,
        p: &str,
        expected: Option<&RemoteVersion>,
    ) -> Result<(), TransportError> {
        let result: Result<(), Error> = async {
            let p = path(p)?;
            let rows = self.entry(&p).await?;
            let row = rows
                .iter()
                .find(|e| e.path == p)
                .ok_or_else(|| fail("WebDAV did not return the requested file"))?;
            if row.entry.is_dir {
                return Err(Box::new(Unsupported(
                    "WebDAV collection deletion is recursive and is not supported",
                )) as Error);
            }
            let tag = dav_etag(row.tag.as_deref())?;
            if checked_tag(&p, &self.http.head(&p).await?, expected)? != tag {
                return Err(fail("WebDAV file changed before deletion"));
            }
            let mut headers = HeaderMap::new();
            headers.insert("if-match", HeaderValue::from_str(&tag)?);
            let response = checked(
                self.http
                    .request(Method::DELETE, self.http.at(&p, false)?, headers)?
                    .send()
                    .await,
            )
            .await?;
            if response.status() == StatusCode::MULTI_STATUS {
                return Err(fail("WebDAV deletion reported partial failure"));
            }
            Ok(())
        }
        .await;
        result.map_err(|source| delete_error(p, source))
    }
    async fn move_file(
        &self,
        from: &str,
        to: &str,
        overwrite: Overwrite<'_>,
    ) -> Result<(), TransportError> {
        let result: Result<(), Error> = async {
            if from.contains(['?', ';']) || to.contains(['?', ';']) { return Err(Box::new(Unsupported("WebDAV moves cannot safely represent question marks or semicolons on all servers")) as Error); }
            if path(from)? == "/" || path(to)? == "/" {
                return Err(fail("cannot move a connection root"));
            }
            let replace = !matches!(overwrite, Overwrite::No);
            let source = self.entry(from).await?;
            if source.first().is_none_or(|e| e.entry.is_dir) {
                return Err(Box::new(Unsupported(
                    "WebDAV directory moves are unavailable; copy individual files instead",
                )) as Error);
            }
            let mut headers = HeaderMap::new();
            headers.insert(
                "destination",
                HeaderValue::from_str(self.http.at(to, false)?.as_str())?,
            );
            headers.insert(
                "overwrite",
                HeaderValue::from_static(if replace { "T" } else { "F" }),
            );
            // Overwrite:T may recursively delete a collection. Refuse all
            // replacement if the target is a collection; source staging names
            // are private and the engine checks file kind before calling us.
            if replace {
                match self.entry(to).await {
                    Ok(target) => {
                        let target = target
                            .first()
                            .ok_or_else(|| fail("WebDAV target metadata missing"))?;
                        if target.entry.is_dir {
                            return Err(fail("refusing to replace a WebDAV collection"));
                        }
                        let tag = dav_etag(target.tag.as_deref())?;
                        if checked_tag(to, &self.http.head(to).await?, overwrite.verified())? != tag { return Err(fail("WebDAV destination changed before replacement")); }
                        headers.insert(
                            "if",
                            HeaderValue::from_str(&format!(
                                "<{}> ([{}])",
                                self.http.at(to, false)?,
                                tag
                            ))?,
                        );
                    }
                    Err(e) if e.downcast_ref::<HttpStatus>().is_some_and(|s| s.0 == 404) => {
                        if overwrite.verified().is_some() {
                            return Err(Box::new(TransportError::Changed { path: to.into() }) as Error);
                        }
                        headers.insert("overwrite", HeaderValue::from_static("F"));
                    }
                    Err(e) => return Err(e),
                }
            }
            let response = self
                .http
                .request(
                    Method::from_bytes(b"MOVE")?,
                    self.http.at(from, false)?,
                    headers,
                )?
                .send()
                .await
                .map_err(http_error)?;
            if response.status() == StatusCode::PRECONDITION_FAILED {
                return Err(Box::new(overwrite.refused(to)) as Error);
            }
            if response.status() == StatusCode::MULTI_STATUS {
                return Err(fail("WebDAV MOVE reported partial failure"));
            }
            checked(Ok(response)).await?;
            Ok(())
        }
        .await;
        result.map_err(|e| match e.downcast::<TransportError>() {
            Ok(e) => *e,
            Err(source) => TransportError::Rename {
                from: from.into(),
                to: to.into(),
                source,
            },
        })
    }
}
fn loopback(url: &Url) -> bool {
    matches!(url.host(), Some(url::Host::Ipv4(a)) if a.is_loopback())
        || matches!(url.host(), Some(url::Host::Ipv6(a)) if a.is_loopback())
}
struct DavEntry {
    path: String,
    entry: Entry,
    tag: Option<String>,
}
fn parse_dav(xml: &str, root: &Url, requested: &str) -> Result<Vec<DavEntry>, Error> {
    let doc = roxmltree::Document::parse(xml)?;
    if doc.root_element().tag_name().name() != "multistatus"
        || doc.root_element().tag_name().namespace() != Some("DAV:")
    {
        return Err(fail("invalid WebDAV multistatus document"));
    }
    let requested = path(requested)?;
    let root_path = crate::http_address::decode(root.path())?;
    let root_path = root_path.trim_end_matches('/');
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for response in doc
        .root_element()
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "response")
    {
        if out.len() >= MAX_ENTRIES {
            return Err(fail("WebDAV listing exceeds 100000 entries"));
        }
        let href = child(response, "href").ok_or_else(|| fail("WebDAV response omitted href"))?;
        // Check the raw href before URL parsing can erase dot components.
        let href_path = if let Ok(url) = Url::parse(href) {
            if url.origin() != root.origin()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(fail(
                    "WebDAV returned an href outside the selected endpoint",
                ));
            }
            url.path().to_owned()
        } else {
            if !href.starts_with('/') || href.contains(['?', '#']) {
                return Err(fail("WebDAV href must be an absolute path"));
            }
            href.to_owned()
        };
        let decoded = crate::http_address::decode(&href_path)?;
        if decoded.split('/').any(|s| s == "." || s == "..") {
            return Err(fail("WebDAV href contains traversal"));
        }
        let relative = decoded
            .strip_prefix(root_path)
            .filter(|s| s.is_empty() || s.starts_with('/'))
            .ok_or_else(|| fail("WebDAV returned a path outside the selected root"))?;
        let p = path(relative)?;
        if p != requested
            && p.rsplit_once('/')
                .map(|(parent, _)| if parent.is_empty() { "/" } else { parent })
                != Some(requested.as_str())
        {
            return Err(fail(
                "WebDAV returned an entry outside the requested directory",
            ));
        }
        if !seen.insert(p.clone()) {
            return Err(fail("duplicate WebDAV listing entry"));
        }
        if let Some(status) = child(response, "status") {
            if status.split_whitespace().nth(1) != Some("200") {
                return Err(fail("WebDAV reported an unreadable listing member"));
            }
        }
        let mut property = None;
        for propstat in response
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "propstat")
        {
            let status =
                child(propstat, "status").ok_or_else(|| fail("WebDAV property status missing"))?;
            if status.split_whitespace().nth(1) == Some("200") {
                property = propstat.children().find(|n| {
                    n.is_element()
                        && n.tag_name().name() == "prop"
                        && n.children()
                            .any(|c| c.is_element() && c.tag_name().name() == "resourcetype")
                });
                if property.is_some() {
                    break;
                }
            }
        }
        let prop = property.ok_or_else(|| fail("WebDAV omitted a readable resource type"))?;
        let is_dir = prop
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "resourcetype")
            .is_some_and(|n| {
                n.children()
                    .any(|n| n.is_element() && n.tag_name().name() == "collection")
            });
        let len = if is_dir {
            0
        } else {
            child(prop, "getcontentlength")
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| fail("WebDAV omitted a file size"))?
        };
        let modified = child(prop, "getlastmodified")
            .and_then(|s| httpdate::parse_http_date(s).ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        let name = p.rsplit('/').next().unwrap_or("").to_owned();
        out.push(DavEntry {
            path: p,
            entry: Entry {
                name,
                len,
                is_dir,
                mode: None,
                modified,
            },
            tag: child(prop, "getetag").map(str::to_owned),
        });
    }
    if !out.iter().any(|e| e.path == requested) {
        return Err(fail("WebDAV listing omitted the requested resource"));
    }
    Ok(out)
}

#[async_trait::async_trait]
impl Transport for WebDav {
    fn describe(&self) -> &'static str {
        "WebDAV"
    }
    async fn list_dir(&mut self, p: &str) -> Result<Vec<Entry>, TransportError> {
        let result: Result<Vec<Entry>, Error> = async {
            let requested = path(p)?;
            let list = self.properties(&requested, true).await?;
            if !list.iter().any(|e| e.path == requested && e.entry.is_dir) {
                return Err(fail("requested WebDAV resource is not a collection"));
            }
            let mut list: Vec<_> = list
                .into_iter()
                .filter(|e| e.path != requested)
                .map(|e| e.entry)
                .collect();
            list.sort_by(listing_order);
            Ok(list)
        }
        .await;
        result.map_err(|source| TransportError::ListDir {
            path: p.into(),
            source,
        })
    }
    async fn list_dirs(&mut self, paths: &[String]) -> Vec<Result<Vec<Entry>, TransportError>> {
        futures::stream::iter(
            paths
                .iter()
                .map(|p| async {
                    let requested = path(p).map_err(|source| TransportError::ListDir {
                        path: p.clone(),
                        source,
                    })?;
                    let list = self.properties(&requested, true).await.map_err(|source| {
                        TransportError::ListDir {
                            path: p.clone(),
                            source,
                        }
                    })?;
                    if !list.iter().any(|e| e.path == requested && e.entry.is_dir) {
                        return Err(TransportError::ListDir {
                            path: p.clone(),
                            source: fail("requested WebDAV resource is not a collection"),
                        });
                    }
                    let mut list: Vec<_> = list
                        .into_iter()
                        .filter(|e| e.path != requested)
                        .map(|e| e.entry)
                        .collect();
                    list.sort_by(listing_order);
                    Ok(list)
                })
                .collect::<Vec<_>>(),
        )
        .buffered(4)
        .collect()
        .await
    }
    async fn create_dir(&mut self, p: &str) -> Result<(), TransportError> {
        let result: Result<(), Error> = async {
            let p = path(p)?;
            let mut current = String::new();
            for component in p.split('/').filter(|s| !s.is_empty()) {
                current.push('/');
                current.push_str(component);
                let response = self
                    .http
                    .request(
                        Method::from_bytes(b"MKCOL")?,
                        self.http.at(&current, true)?,
                        HeaderMap::new(),
                    )?
                    .send()
                    .await
                    .map_err(http_error)?;
                if response.status() == StatusCode::METHOD_NOT_ALLOWED {
                    if !self
                        .properties(&current, true)
                        .await?
                        .iter()
                        .any(|e| e.path == current && e.entry.is_dir)
                    {
                        return Err(fail("WebDAV path exists but is not a collection"));
                    }
                } else {
                    checked(Ok(response)).await?;
                }
            }
            Ok(())
        }
        .await;
        result.map_err(|source| transfer(p, source))
    }
    async fn remove_file(&mut self, p: &str) -> Result<(), TransportError> {
        self.delete(p, None).await
    }
    async fn remove_if_unchanged(
        &mut self,
        p: &str,
        expected: &RemoteVersion,
    ) -> Result<(), TransportError> {
        self.delete(p, Some(expected)).await
    }
    async fn remove_dir(&mut self, p: &str) -> Result<(), TransportError> {
        Err(TransportError::Remove {
            path: p.into(),
            source: Box::new(Unsupported(
                "WebDAV cannot atomically delete only an empty collection; nothing was removed",
            )),
        })
    }
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), TransportError> {
        self.move_file(from, to, Overwrite::No).await
    }
    async fn size_of(&mut self, p: &str) -> Result<u64, TransportError> {
        let h = self.http.head(p).await.map_err(|e| transfer(p, e))?;
        content_length(&h).map_err(|e| transfer(p, e))
    }
    async fn file_version(&mut self, p: &str) -> Result<RemoteVersion, TransportError> {
        self.http
            .head(p)
            .await
            .and_then(|headers| version(&headers))
            .map_err(|e| transfer(p, e))
    }
    async fn realpath(&mut self, p: &str) -> Result<String, TransportError> {
        path(p).map_err(|e| transfer(p, e))
    }
    async fn read_checked(
        &mut self,
        remote: &str,
        check: crate::ReadCheck<'_>,
        length: u64,
        progress: &mut Progress<'_>,
    ) -> Result<Option<RemoteVersion>, TransportError> {
        self.http
            .read_checked(remote, check, length, progress)
            .await
    }
    async fn download(
        &mut self,
        remote: &str,
        local: &Path,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        self.http.download(remote, local, progress).await
    }
    async fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        if remote.contains(['?', ';']) {
            return Err(transfer(
                remote,
                Box::new(Unsupported(
                    "WebDAV upload names cannot contain question marks or semicolons",
                )) as Error,
            ));
        }
        let stage = format!("{remote}.filepart");
        let size = tokio::fs::metadata(local)
            .await
            .map_err(|e| transfer(remote, e))?
            .len();
        let result = if size > dav_resume::CHUNKED_ABOVE && self.partial_put(remote).await {
            self.http
                .put_chunked(local, &stage, &self.records, progress)
                .await
                .map_err(|e| match e.downcast::<TransportError>() {
                    Ok(e) => *e,
                    Err(e) => transfer(&stage, e),
                })?
        } else {
            self.http.put_file(local, &stage, None, progress).await?
        };
        self.move_file(&stage, remote, Overwrite::Current).await?;
        Ok(result)
    }
    async fn commit_upload(
        &mut self,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<(), TransportError> {
        self.move_file(from, to, replace.into()).await
    }
    async fn commit_upload_with_progress(
        &mut self,
        from: &str,
        to: &str,
        previous: Option<&RemoteVersion>,
        progress: &mut Progress<'_>,
    ) -> Result<(), TransportError> {
        if progress(0).is_break() {
            return Err(TransportError::Interrupted {
                path: to.into(),
                bytes_done: 0,
            });
        }
        self.move_file(from, to, Overwrite::guarded(previous)).await
    }
    async fn discard_partial_upload(&mut self, staged: &str) -> Result<(), TransportError> {
        // The staging file itself is visible and removed like any file; the
        // record of how far it got is ours, and local.
        let url = self
            .http
            .at(staged, false)
            .map_err(|e| transfer(staged, e))?;
        self.records.forget(url.as_str()).await;
        Ok(())
    }
    async fn close(self: Box<Self>) -> Result<(), TransportError> {
        Ok(())
    }
}

impl S3 {
    pub async fn connect(address: &S3Address, secret_key: &str) -> Result<Self, TransportError> {
        let result: Result<Self, Error> = async {
            let validated =
                S3Address::parse(&address.render())?.ok_or_else(|| fail("invalid S3 target"))?;
            if validated != *address {
                return Err(fail("S3 endpoint is not canonical"));
            }
            if secret_key.is_empty() {
                return Err(fail("S3 secret access key is empty"));
            }
            let root = url_at(&Url::parse(&address.endpoint)?, &address.bucket, true)?;
            let this = Self {
                conditionals: std::sync::atomic::AtomicBool::new(false),
                limits: s3_multipart::Limits::default(),
                complete_conditions: std::sync::Mutex::new([None; 2]),
                http: Http {
                    client: client()?,
                    root,
                    auth: Auth::S3 {
                        access_key: address.access_key.clone(),
                        secret: secret_key.into(),
                        region: address.region.clone(),
                    },
                },
            };
            checked(
                this.http
                    .request(Method::HEAD, this.http.root.clone(), HeaderMap::new())?
                    .send()
                    .await,
            )
            .await?;
            Ok(this)
        }
        .await;
        result.map_err(|source| TransportError::Connect {
            host: address.render(),
            source,
        })
    }
    /// Change the multipart thresholds. For tests that need multipart
    /// behavior without gigabytes of fixture data; S3 still enforces its own
    /// 5 MiB minimum part.
    #[doc(hidden)]
    pub fn set_limits(&mut self, limits: S3Limits) {
        self.limits = limits;
    }
    async fn probe_name(&self, near: &str) -> Result<String, Error> {
        probe_name(near).await
    }
    /// Compatible services sometimes ignore unfamiliar conditional headers.
    /// Verify both required conditions against our own random probe, never
    /// against a user's file. A server that ignores either cannot remove or
    /// replace any user object through this arm.
    async fn ensure_conditionals(&self, near: &str) -> Result<(), Error> {
        use std::sync::atomic::Ordering;
        if self.conditionals.load(Ordering::Relaxed) {
            return Ok(());
        }
        let probe = self.probe_name(near).await?;
        let url = self.http.at(&probe, false)?;
        let mut create = HeaderMap::new();
        create.insert("if-none-match", HeaderValue::from_static("*"));
        checked(
            self.http
                .request(Method::PUT, url.clone(), create.clone())?
                .body("owlery protocol capability probe")
                .send()
                .await,
        )
        .await?;
        let outcome: Result<(), Error> = async {
            let response = self
                .http
                .request(Method::PUT, url.clone(), create)?
                .body("a server must refuse this replacement")
                .send()
                .await
                .map_err(http_error)?;
            if response.status() != StatusCode::PRECONDITION_FAILED {
                return Err(Box::new(Unsupported(
                    "S3 server does not enforce conditional creation; no user object was changed",
                )) as Error);
            }
            let mut condition = HeaderMap::new();
            condition.insert(
                "if-match",
                HeaderValue::from_static("\"owlery-deliberately-wrong-etag\""),
            );
            let response = self.http.request(Method::PUT, url.clone(), condition.clone())?.body("a server must refuse this stale replacement").send().await.map_err(http_error)?;
            if response.status() != StatusCode::PRECONDITION_FAILED { return Err(Box::new(Unsupported("S3 server does not enforce conditional replacement; no user object was changed")) as Error); }
            let response = self
                .http
                .request(Method::DELETE, url.clone(), condition)?
                .send()
                .await
                .map_err(http_error)?;
            if response.status() != StatusCode::PRECONDITION_FAILED {
                return Err(Box::new(Unsupported(
                    "S3 server does not enforce conditional deletion; no user object was changed",
                )) as Error);
            }
            Ok(())
        }
        .await;
        // Only this random probe is ours to clean. If cleanup fails we leave
        // a harmless named object, never broaden the deletion or hide failure.
        let cleanup = checked(
            self.http
                .request(Method::DELETE, url, HeaderMap::new())?
                .send()
                .await,
        )
        .await;
        outcome?;
        cleanup?;
        self.conditionals.store(true, Ordering::Relaxed);
        Ok(())
    }
    async fn listing(&self, p: &str) -> Result<Vec<Entry>, Error> {
        let p = path(p)?;
        let prefix = if p == "/" {
            String::new()
        } else {
            format!("{}/", p.trim_start_matches('/'))
        };
        let mut continuation = None::<String>;
        let mut tokens = BTreeSet::new();
        let mut all = BTreeMap::new();
        let mut marker = false;
        loop {
            let mut url = self.http.root.clone();
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("list-type", "2")
                    .append_pair("delimiter", "/")
                    .append_pair("encoding-type", "url")
                    .append_pair("prefix", &prefix)
                    .append_pair("max-keys", "1000");
                if let Some(token) = &continuation {
                    q.append_pair("continuation-token", token);
                }
            }
            let response = checked(
                self.http
                    .request(Method::GET, url, HeaderMap::new())?
                    .send()
                    .await,
            )
            .await?;
            let body = xml_body(response).await?;
            let page = parse_s3(&body, &prefix)?;
            marker |= page.marker;
            for e in page.entries {
                // A file named 'x' and a prefix 'x/' cannot both be represented
                // safely as a filesystem row. Refuse the complete listing.
                if all.insert(e.name.clone(), e).is_some() {
                    return Err(fail(
                        "S3 listing contains a file/prefix collision or duplicate entry",
                    ));
                }
                if all.len() > MAX_ENTRIES {
                    return Err(fail(
                        "S3 listing exceeds 100000 entries; refusing partial results",
                    ));
                }
            }
            if !page.truncated {
                break;
            }
            let token = page
                .next
                .ok_or_else(|| fail("truncated S3 listing omitted continuation token"))?;
            if token.is_empty() || !tokens.insert(token.clone()) || tokens.len() > MAX_ENTRIES {
                return Err(fail("S3 listing repeated its continuation token"));
            }
            continuation = Some(token);
        }
        if p != "/" && all.is_empty() && !marker {
            return Err(Box::new(HttpStatus(404)));
        }
        let mut rows: Vec<_> = all.into_values().collect();
        rows.sort_by(listing_order);
        Ok(rows)
    }
    async fn delete(
        &self,
        p: &str,
        expected: Option<&RemoteVersion>,
    ) -> Result<(), TransportError> {
        let result: Result<(), Error> = async {
            if path(p)? == "/" {
                return Err(fail("cannot remove a bucket root"));
            }
            self.ensure_conditionals(p).await?;
            let h = self.http.head(p).await?;
            let mut headers = HeaderMap::new();
            headers.insert(
                "if-match",
                HeaderValue::from_str(&checked_tag(p, &h, expected)?)?,
            );
            checked(
                self.http
                    .request(Method::DELETE, self.http.at(p, false)?, headers)?
                    .send()
                    .await,
            )
            .await?;
            Ok(())
        }
        .await;
        result.map_err(|source| delete_error(p, source))
    }
    async fn copy_file(
        &self,
        from: &str,
        to: &str,
        overwrite: Overwrite<'_>,
        progress: &mut Progress<'_>,
    ) -> Result<(), TransportError> {
        let result: Result<(), Error> = async {
            if progress(0).is_break() { return Err(Box::new(TransportError::Interrupted { path: to.into(), bytes_done: 0 }) as Error); }
            if path(from)? == "/" || path(to)? == "/" || path(from)? == path(to)? {
                return Err(fail("source and destination must be different files"));
            }
            self.ensure_conditionals(from).await?;
            let head = self.http.head(from).await?;
            let total = content_length(&head)?;
            if total > s3_multipart::MAX_OBJECT {
                return Err(Box::new(Unsupported("S3 objects are limited to 5 TiB")) as Error);
            }
            let tag = etag(&head)?;
            // The destination condition, decided once for either way of
            // writing it.
            let condition = if !matches!(overwrite, Overwrite::No) {
                match self.http.head(to).await {
                    Ok(headers) => s3_multipart::Condition::Matches(checked_tag(to, &headers, overwrite.verified())?),
                    Err(e) if e.downcast_ref::<HttpStatus>().is_some_and(|s| s.0 == 404) => {
                        if overwrite.verified().is_some() {
                            return Err(Box::new(TransportError::Changed { path: to.into() }) as Error);
                        }
                        s3_multipart::Condition::Absent
                    }
                    Err(e) => return Err(e),
                }
            } else {
                s3_multipart::Condition::Absent
            };
            if total > self.limits.single_put {
                self.copy_multipart(from, to, total, &tag, &condition, progress)
                    .await?;
                let mut delete_headers = HeaderMap::new();
                delete_headers.insert("if-match", HeaderValue::from_str(&tag)?);
                checked(
                    self.http
                        .request(Method::DELETE, self.http.at(from, false)?, delete_headers)?
                        .send()
                        .await,
                )
                .await
                .map_err(SourceKept::wrap)?;
                return Ok(());
            }
            // CopyObject has conditions on its SOURCE, not an atomic
            // destination-if-absent condition. Stream GET into a conditional
            // PutObject instead. This costs relay bytes but preserves data.
            let mut get_headers = HeaderMap::new();
            get_headers.insert("if-match", HeaderValue::from_str(&tag)?);
            let get = checked(
                self.http
                    .request(Method::GET, self.http.at(from, false)?, get_headers)?
                    .send()
                    .await,
            )
            .await?;
            if content_length(get.headers())? != total || etag(get.headers())? != tag {
                return Err(fail("S3 source changed before commit"));
            }
            let mut put_headers = HeaderMap::new();
            put_headers.insert("content-length", HeaderValue::from(total));
            match &condition {
                s3_multipart::Condition::Matches(tag) => {
                    put_headers.insert("if-match", HeaderValue::from_str(tag)?);
                }
                s3_multipart::Condition::Absent => {
                    put_headers.insert("if-none-match", HeaderValue::from_static("*"));
                }
            }
            let (tx,rx)=tokio::sync::mpsc::channel::<Vec<u8>>(1);
            let stream=futures::stream::unfold(rx,|mut rx|async{rx.recv().await.map(|bytes|(Ok::<_,std::io::Error>(bytes),rx))});
            let request=self.http.request(Method::PUT,self.http.at(to,false)?,put_headers)?.body(reqwest::Body::wrap_stream(stream));
            let send=request.send();tokio::pin!(send);
            let feed=async {
                let mut get=get; let mut done=0u64;
                while let Some(chunk)=get.chunk().await.map_err(http_error)? {
                    for chunk in chunk.chunks(CHUNK) {
                    done=done.checked_add(chunk.len() as u64).ok_or_else(||fail("S3 relay byte count overflow"))?;
                    if done>total { return Err(fail("S3 source grew during relay")); }
                    // One read plus one write across the capped host's link.
                    if progress(done.saturating_mul(2)).is_break() { return Err(Box::new(TransportError::Interrupted{path:to.into(),bytes_done:done}) as Error); }
                    tx.send(chunk.to_vec()).await.map_err(|_|fail("S3 commit stopped accepting bytes"))?;
                    }
                }
                drop(tx);
                if done!=total {return Err(fail("S3 source shrank during relay"));}
                Ok::<(),Error>(())
            };tokio::pin!(feed);
            let response=tokio::select!{
                result=&mut send=>{let response=result.map_err(http_error)?;if response.status().is_success(){feed.await?;}response},
                result=&mut feed=>{result?;send.await.map_err(http_error)?},
            };
            if response.status() == StatusCode::PRECONDITION_FAILED {
                return Err(Box::new(overwrite.refused(to)) as Error);
            }
            checked(Ok(response)).await?;
            let mut delete_headers = HeaderMap::new();
            delete_headers.insert("if-match", HeaderValue::from_str(&tag)?);
            checked(
                self.http
                    .request(Method::DELETE, self.http.at(from, false)?, delete_headers)?
                    .send()
                    .await,
            )
            .await
            .map_err(SourceKept::wrap)?;
            Ok(())
        }
        .await;
        result.map_err(|e| match e.downcast::<TransportError>() {
            Ok(e) => *e,
            Err(source) => TransportError::Rename {
                from: from.into(),
                to: to.into(),
                source,
            },
        })
    }
}
/// The copy landed and the source could not be removed afterwards.
///
/// For a commit that is success: the file is where it was asked to be, and
/// the leftover is the stage, which the engine discards anyway. Reported as a
/// failed commit, it was retried, and the retry met the file it had already
/// written (2026-12-09). For a rename it is a different failure from one that
/// moved nothing, and says so.
#[derive(Debug)]
struct SourceKept(Error);
impl SourceKept {
    fn wrap(e: Error) -> Error {
        Box::new(SourceKept(e))
    }
    fn is(e: &TransportError) -> bool {
        std::error::Error::source(e).is_some_and(|s| s.downcast_ref::<SourceKept>().is_some())
    }
}
impl std::fmt::Display for SourceKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the copy was made, but the original could not be removed: {}",
            self.0
        )
    }
}
impl std::error::Error for SourceKept {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}
/// A commit whose only failure was leaving its stage behind succeeded.
fn committed(result: Result<(), TransportError>, stage: &str) -> Result<(), TransportError> {
    match result {
        Err(e) if SourceKept::is(&e) => {
            tracing::warn!(stage, error = %e, "committed; the staged copy was left behind");
            Ok(())
        }
        other => other,
    }
}
struct S3Page {
    entries: Vec<Entry>,
    truncated: bool,
    next: Option<String>,
    marker: bool,
}
fn parse_s3(xml: &str, prefix: &str) -> Result<S3Page, Error> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    if root.tag_name().name() != "ListBucketResult" || child(root, "EncodingType") != Some("url") {
        return Err(fail("invalid or unencoded S3 listing response"));
    }
    let truncated = match child(root, "IsTruncated") {
        Some("true") => true,
        Some("false") => false,
        _ => return Err(fail("S3 listing omitted truncation status")),
    };
    let mut entries = Vec::new();
    let mut marker = false;
    for row in root.children().filter(|n| n.is_element()) {
        let is_dir = row.tag_name().name() == "CommonPrefixes";
        if !is_dir && row.tag_name().name() != "Contents" {
            continue;
        }
        let key = child(row, if is_dir { "Prefix" } else { "Key" })
            .ok_or_else(|| fail("S3 listing omitted an object key"))?;
        let key = crate::http_address::decode_s3_key(key)?;
        if key == prefix {
            if is_dir || child(row, "Size") != Some("0") {
                return Err(fail(
                    "S3 directory marker holds data and cannot be treated as an empty directory",
                ));
            }
            marker = true;
            continue;
        }
        let name = key
            .strip_prefix(prefix)
            .ok_or_else(|| fail("S3 listing escaped requested prefix"))?;
        let name = if is_dir {
            name.strip_suffix('/')
                .ok_or_else(|| fail("S3 common prefix lacks delimiter"))?
        } else {
            name
        };
        if name.is_empty()
            || name.contains('/')
            || name == "."
            || name == ".."
            || name.contains('\\')
        {
            return Err(fail(
                "S3 key cannot be represented as one safe filesystem entry",
            ));
        }
        let len = if is_dir {
            0
        } else {
            child(row, "Size")
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| fail("S3 listing omitted an object size"))?
        };
        let modified = child(row, "LastModified")
            .and_then(|s| {
                time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
            })
            .map(|t| t.unix_timestamp());
        entries.push(Entry {
            name: name.into(),
            len,
            is_dir,
            mode: None,
            modified,
        });
    }
    Ok(S3Page {
        entries,
        truncated,
        next: child(root, "NextContinuationToken").map(str::to_owned),
        marker,
    })
}
#[async_trait::async_trait]
impl Transport for S3 {
    fn describe(&self) -> &'static str {
        "S3-compatible object storage"
    }
    async fn list_dir(&mut self, p: &str) -> Result<Vec<Entry>, TransportError> {
        self.listing(p)
            .await
            .map_err(|source| TransportError::ListDir {
                path: p.into(),
                source,
            })
    }
    async fn list_dirs(&mut self, paths: &[String]) -> Vec<Result<Vec<Entry>, TransportError>> {
        futures::stream::iter(
            paths
                .iter()
                .map(|p| async {
                    self.listing(p)
                        .await
                        .map_err(|source| TransportError::ListDir {
                            path: p.clone(),
                            source,
                        })
                })
                .collect::<Vec<_>>(),
        )
        .buffered(4)
        .collect()
        .await
    }
    async fn create_dir(&mut self, p: &str) -> Result<(), TransportError> {
        let result: Result<(), Error> = async {
            let p = path(p)?;
            if p == "/" {
                return Ok(());
            }
            self.ensure_conditionals(&p).await?;
            // A marker represents an empty directory. It never deletes or
            // replaces any object, including a same-name file.
            match self.http.head(&p).await {
                Ok(_) => return Err(fail("an S3 object already has this directory's name")),
                Err(e) if e.downcast_ref::<HttpStatus>().is_some_and(|s| s.0 == 404) => {}
                Err(e) => return Err(e),
            }
            let mut h = HeaderMap::new();
            h.insert("if-none-match", HeaderValue::from_static("*"));
            h.insert("content-length", HeaderValue::from_static("0"));
            let response = self
                .http
                .request(Method::PUT, self.http.at(&p, true)?, h)?
                .body(Vec::new())
                .send()
                .await
                .map_err(http_error)?;
            if response.status() != StatusCode::PRECONDITION_FAILED {
                checked(Ok(response)).await?;
            }
            Ok(())
        }
        .await;
        result.map_err(|e| transfer(p, e))
    }
    async fn remove_file(&mut self, p: &str) -> Result<(), TransportError> {
        self.delete(p, None).await
    }
    async fn remove_if_unchanged(
        &mut self,
        p: &str,
        expected: &RemoteVersion,
    ) -> Result<(), TransportError> {
        self.delete(p, Some(expected)).await
    }
    async fn remove_dir(&mut self, p: &str) -> Result<(), TransportError> {
        let result: Result<(), Error> = async {
            if path(p)? == "/" {
                return Err(fail("cannot remove a bucket root"));
            }
            if !self.listing(p).await?.is_empty() {
                return Err(fail("directory is not empty"));
            }
            // Only the explicit marker is deleted. Even a child created after
            // the listing remains untouched, unlike recursive WebDAV DELETE.
            checked(
                self.http
                    .request(Method::DELETE, self.http.at(p, true)?, HeaderMap::new())?
                    .send()
                    .await,
            )
            .await?;
            Ok(())
        }
        .await;
        result.map_err(|source| TransportError::Remove {
            path: p.into(),
            source,
        })
    }
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), TransportError> {
        self.copy_file(from, to, Overwrite::No, &mut |_| {
            std::ops::ControlFlow::Continue(())
        })
        .await
    }
    async fn rename_with_progress(
        &mut self,
        from: &str,
        to: &str,
        progress: &mut Progress<'_>,
    ) -> Result<(), TransportError> {
        self.copy_file(from, to, Overwrite::No, progress).await
    }
    async fn size_of(&mut self, p: &str) -> Result<u64, TransportError> {
        let h = self.http.head(p).await.map_err(|e| transfer(p, e))?;
        content_length(&h).map_err(|e| transfer(p, e))
    }
    async fn file_version(&mut self, p: &str) -> Result<RemoteVersion, TransportError> {
        self.http
            .head(p)
            .await
            .and_then(|headers| version(&headers))
            .map_err(|e| transfer(p, e))
    }
    async fn realpath(&mut self, p: &str) -> Result<String, TransportError> {
        path(p).map_err(|e| transfer(p, e))
    }
    async fn read_checked(
        &mut self,
        remote: &str,
        check: crate::ReadCheck<'_>,
        length: u64,
        progress: &mut Progress<'_>,
    ) -> Result<Option<RemoteVersion>, TransportError> {
        self.http
            .read_checked(remote, check, length, progress)
            .await
    }
    async fn download(
        &mut self,
        remote: &str,
        local: &Path,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        self.http.download(remote, local, progress).await
    }
    async fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        progress: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        self.upload_with_commit_progress(local, remote, progress, &mut |_| {
            std::ops::ControlFlow::Continue(())
        })
        .await
    }
    async fn upload_with_commit_progress(
        &mut self,
        local: &Path,
        remote: &str,
        progress: &mut Progress<'_>,
        relay: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        let stage = format!("{remote}.filepart");
        let size = tokio::fs::metadata(local)
            .await
            .map_err(|e| transfer(remote, e))?
            .len();
        let result = if size > self.limits.multipart_above {
            self.put_multipart(local, &stage, progress)
                .await
                .map_err(|e| match e.downcast::<TransportError>() {
                    Ok(e) => *e,
                    Err(e) => transfer(&stage, e),
                })?
        } else {
            self.http
                .put_file(local, &stage, Some(MAX_OBJECT), progress)
                .await?
        };
        committed(
            self.copy_file(&stage, remote, Overwrite::Current, relay)
                .await,
            &stage,
        )?;
        Ok(result)
    }
    async fn commit_upload(
        &mut self,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<(), TransportError> {
        committed(
            self.copy_file(from, to, replace.into(), &mut |_| {
                std::ops::ControlFlow::Continue(())
            })
            .await,
            from,
        )
    }
    async fn commit_upload_with_progress(
        &mut self,
        from: &str,
        to: &str,
        previous: Option<&RemoteVersion>,
        progress: &mut Progress<'_>,
    ) -> Result<(), TransportError> {
        committed(
            self.copy_file(from, to, Overwrite::guarded(previous), progress)
                .await,
            from,
        )
    }
    async fn discard_partial_upload(&mut self, staged: &str) -> Result<(), TransportError> {
        self.discard_unfinished(staged)
            .await
            .map_err(|source| TransportError::Remove {
                path: staged.into(),
                source,
            })
    }
    async fn close(self: Box<Self>) -> Result<(), TransportError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::ControlFlow;

    #[test]
    fn signature_matches_independent_botocore_vector() {
        // Botocore S3SigV4Auth canonical_request/string_to_sign/signature,
        // fixed date and credentials, including UTF-8 and reserved URI bytes.
        let url = Url::parse("https://s3.us-east-1.amazonaws.com/bucket/snow%20%E2%98%83%20%2B%25%3F?list-type=2&prefix=a%2Bb%2F").unwrap();
        let signed = sign(
            &Method::GET,
            &url,
            HeaderMap::new(),
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "us-east-1",
            "20130524T000000Z",
        )
        .unwrap();
        let value = signed["authorization"].to_str().unwrap();
        assert!(
            value.ends_with(
                "Signature=6a5ad05dddfe222c8267e5d338894e5e4f8cae24057dc61c539c28af418bfd6d"
            ),
            "{value}"
        );
        assert!(signed["authorization"].is_sensitive());
    }
    #[test]
    fn paths_are_not_interpreted_as_urls_or_normalized_away() {
        let root = Url::parse("https://host/dav/").unwrap();
        assert_eq!(
            url_at(&root, "/snow ☃ + %#?.bin", false).unwrap().as_str(),
            "https://host/dav/snow%20%E2%98%83%20%2B%20%25%23%3F.bin"
        );
        for p in ["a//b", "a/../b", "a/./b", "a\\b", "a\0b"] {
            assert!(path(p).is_err(), "{p}");
        }
        assert_eq!(
            url_at(&root, "/https://evil", false)
                .unwrap_err()
                .to_string(),
            "remote paths may not contain empty or dot components"
        );
    }
    fn dav_xml(href: &str, property: &str) -> String {
        format!("<d:multistatus xmlns:d='DAV:'><d:response><d:href>{href}</d:href><d:propstat><d:prop>{property}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>")
    }
    #[test]
    fn webdav_walk_refuses_outside_unreadable_and_incomplete_entries() {
        let root = Url::parse("https://host/dav/").unwrap();
        let directory = "<d:resourcetype><d:collection/></d:resourcetype>";
        for href in [
            "https://evil/dav/",
            "/other/",
            "/dav/../other/",
            "/dav/deeper/child",
            "/dav/%FF",
            "/dav/%00",
        ] {
            assert!(
                parse_dav(&dav_xml(href, directory), &root, "/").is_err(),
                "{href}"
            );
        }
        assert!(parse_dav(
            &dav_xml("/dav/", "<d:getcontentlength>2</d:getcontentlength>"),
            &root,
            "/"
        )
        .is_err());
        assert!(parse_dav(&dav_xml("/dav/file", "<d:resourcetype/>"), &root, "/file").is_err());
        assert!(parse_dav(
            &dav_xml("/dav/", directory).replace("200 OK", "403 Forbidden"),
            &root,
            "/"
        )
        .is_err());
        assert!(parse_dav(&dav_xml("/dav/", directory), &root, "/").is_ok());
    }
    fn s3_xml(entries: &str, tail: &str) -> String {
        format!(
            "<ListBucketResult><EncodingType>url</EncodingType>{entries}{tail}</ListBucketResult>"
        )
    }
    #[test]
    fn s3_walk_refuses_incomplete_or_unrepresentable_keys() {
        assert!(parse_s3(&s3_xml("", ""), "").is_err());
        for key in ["other/file", "dir/a/b", "dir/..", "dir/%00", "dir/%FF"] {
            let body = s3_xml(
                &format!("<Contents><Key>{key}</Key><Size>1</Size></Contents>"),
                "<IsTruncated>false</IsTruncated>",
            );
            assert!(parse_s3(&body, "dir/").is_err(), "{key}");
        }
        let page = parse_s3(&s3_xml("<Contents><Key>dir/a%2Bb</Key><Size>4</Size></Contents>", "<IsTruncated>true</IsTruncated><NextContinuationToken>opaque+/=</NextContinuationToken>"), "dir/").unwrap();
        assert_eq!(page.entries[0].name, "a+b");
        assert!(page.truncated);
        assert_eq!(page.next.as_deref(), Some("opaque+/="));
    }
    #[test]
    fn an_s3_key_with_a_space_lists_under_its_own_name() {
        // `encoding-type=url` is form encoding: AWS and MinIO send a space as
        // `+`, and a real plus as `%2B`. Read as a plain URL path, "my
        // report.pdf" listed as "my+report.pdf", and every operation on it
        // then named a key that does not exist (2026-12-09).
        let page = parse_s3(
            &s3_xml(
                "<Contents><Key>dir/my+report.pdf</Key><Size>4</Size></Contents>\
                 <CommonPrefixes><Prefix>dir/two+words/</Prefix></CommonPrefixes>",
                "<IsTruncated>false</IsTruncated>",
            ),
            "dir/",
        )
        .unwrap();
        assert_eq!(page.entries[0].name, "my report.pdf");
        assert_eq!(page.entries[1].name, "two words");
    }
    struct Reply {
        status: u16,
        headers: &'static str,
        body: String,
    }
    async fn server(replies: Vec<Reply>) -> (Url, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for reply in replies {
                let (mut socket, _) =
                    tokio::time::timeout(Duration::from_secs(5), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buf = [0; 1024];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buf[..n]);
                    if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let request = String::from_utf8(bytes[..end].to_vec()).unwrap();
                let len = request
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|v| v.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                while bytes.len() < end + len {
                    let mut buf = [0; 1024];
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buf[..n]);
                }
                requests.push(request);
                // A HEAD reply may state the entity's length itself.
                let length = if reply
                    .headers
                    .to_ascii_lowercase()
                    .contains("content-length:")
                {
                    String::new()
                } else {
                    format!("Content-Length: {}\r\n", reply.body.len())
                };
                let response = format!(
                    "HTTP/1.1 {} Reply\r\nConnection: close\r\n{length}{}\r\n{}",
                    reply.status, reply.headers, reply.body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        (url, task)
    }
    fn http(root: Url) -> Http {
        Http {
            client: client().unwrap(),
            root,
            auth: Auth::Dav {
                user: "user".into(),
                password: "do-not-expose".into(),
            },
        }
    }
    #[tokio::test]
    async fn credentials_do_not_follow_redirects_or_enter_errors() {
        let (url, requests) = server(vec![Reply {
            status: 302,
            headers: "Location: http://127.0.0.1:9/stolen\r\n",
            body: "do-not-expose".into(),
        }])
        .await;
        let e = http(url).head("file").await.unwrap_err();
        assert_eq!(e.downcast_ref::<HttpStatus>().unwrap().0, 302);
        assert!(!e.to_string().contains("do-not-expose"));
        assert_eq!(requests.await.unwrap().len(), 1);
    }
    #[tokio::test]
    async fn s3_listing_follows_every_page_and_fails_closed_without_token() {
        let (url, requests) = server(vec![Reply { status:200,headers:"",body:s3_xml("<Contents><Key>a</Key><Size>1</Size></Contents>","<IsTruncated>true</IsTruncated><NextContinuationToken>next+/=</NextContinuationToken>") },Reply { status:200,headers:"",body:s3_xml("<Contents><Key>b</Key><Size>2</Size></Contents>","<IsTruncated>false</IsTruncated>") }]).await;
        let s3 = S3 {
            http: http(url),
            conditionals: std::sync::atomic::AtomicBool::new(true),
            limits: s3_multipart::Limits::default(),
            complete_conditions: std::sync::Mutex::new([None; 2]),
        };
        let rows = s3.listing("/").await.unwrap();
        assert_eq!(
            rows.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert!(requests.await.unwrap()[1].contains("continuation-token=next%2B%2F%3D"));
        let (url, task) = server(vec![Reply {
            status: 200,
            headers: "",
            body: s3_xml(
                "<Contents><Key>a</Key><Size>1</Size></Contents>",
                "<IsTruncated>true</IsTruncated>",
            ),
        }])
        .await;
        assert!(S3 {
            http: http(url),
            conditionals: std::sync::atomic::AtomicBool::new(true),
            limits: s3_multipart::Limits::default(),
            complete_conditions: std::sync::Mutex::new([None; 2]),
        }
        .listing("/")
        .await
        .is_err());
        task.await.unwrap();
    }
    #[tokio::test]
    async fn webdav_collection_removal_never_sends_delete() {
        let mut dav = WebDav {
            http: http(Url::parse("http://127.0.0.1:9/").unwrap()),
            partial_put: std::sync::Mutex::new(None),
            records: dav_resume::Records::at("/nonexistent".into()),
        };
        assert_eq!(
            dav.remove_dir("/user-data").await.unwrap_err().reason(),
            crate::Reason::Unsupported
        );
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::write(&source, b"saved").unwrap();
        assert_eq!(
            dav.upload(&source, "/ambiguous?query", &mut |_| ControlFlow::Continue(
                ()
            ))
            .await
            .unwrap_err()
            .reason(),
            crate::Reason::Unsupported
        );
    }
    #[tokio::test]
    async fn checked_mutations_send_the_verified_condition_and_report_late_refusals() {
        let file = |p| {
            Reply {
            status: 207,
            headers: "",
            body: dav_xml(p, "<d:resourcetype/><d:getcontentlength>3</d:getcontentlength><d:getetag>old</d:getetag>"),
        }
        };
        let ok = |tag| Reply {
            status: 200,
            headers: tag,
            body: "abc".into(),
        };
        let version = RemoteVersion {
            length: 3,
            identity: Identity::EntityTag("\"old\"".into()),
        };
        for (dav, delete) in [(false, true), (true, true), (false, false), (true, false)] {
            let mut replies = Vec::new();
            if !delete {
                replies.push(if dav {
                    file("/stage")
                } else {
                    ok("ETag: \"stage\"\r\n")
                });
            }
            if dav {
                replies.push(file("/target"));
            }
            replies.push(ok("ETag: \"old\"\r\n"));
            if !delete && !dav {
                replies.push(ok("ETag: \"stage\"\r\n"));
            }
            replies.push(Reply {
                status: 412,
                headers: "",
                body: String::new(),
            });
            let (url, requests) = server(replies).await;
            let mut store: Box<dyn Transport> = if dav {
                Box::new(WebDav {
                    http: http(url.clone()),
                    partial_put: std::sync::Mutex::new(None),
                    records: dav_resume::Records::at("/nonexistent".into()),
                })
            } else {
                Box::new(S3 {
                    http: http(url.clone()),
                    conditionals: std::sync::atomic::AtomicBool::new(true),
                    limits: s3_multipart::Limits::default(),
                    complete_conditions: std::sync::Mutex::new([None; 2]),
                })
            };
            let result = if delete {
                store.remove_if_unchanged("/target", &version).await
            } else {
                store
                    .commit_upload_with_progress("/stage", "/target", Some(&version), &mut |_| {
                        ControlFlow::Continue(())
                    })
                    .await
            };
            let requests = requests.await.unwrap();
            let request = requests.last().unwrap().to_ascii_lowercase();
            if dav && !delete {
                assert!(request.starts_with("move /stage "));
                assert!(request.contains(&format!("if: <{url}target> ([\"old\"])")));
            } else {
                assert!(request.starts_with(if delete {
                    "delete /target "
                } else {
                    "put /target "
                }));
                assert!(request.contains("if-match: \"old\""));
            }
            assert!(
                matches!(result, Err(TransportError::Changed { .. })),
                "dav={dav}, delete={delete}: {result:?}"
            );
        }
    }

    #[test]
    fn a_version_is_a_single_strong_entity_tag() {
        let mut h = HeaderMap::new();
        h.insert("etag", HeaderValue::from_static("\"one\", \"two\""));
        assert!(etag(&h).is_err());
        h.insert("etag", HeaderValue::from_static("\"one\""));
        h.append("etag", HeaderValue::from_static("\"two\""));
        assert!(etag(&h).is_err());
        h.insert("etag", HeaderValue::from_static("\"one,two\""));
        assert_eq!(etag(&h).unwrap(), "\"one,two\"");
    }

    #[tokio::test]
    async fn verification_requires_the_same_http_version_even_after_the_last_byte() {
        let head = |headers| Reply {
            status: 200,
            headers,
            body: String::new(),
        };
        let (url, requests) = server(vec![
            head("ETag: \"v1\"\r\nContent-Length: 3\r\n"),
            Reply {
                status: 200,
                headers: "ETag: \"v1\"\r\n",
                body: "abc".into(),
            },
            head("ETag: \"v2\"\r\nContent-Length: 3\r\n"),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("local");
        std::fs::write(&target, b"abc").unwrap();
        let same = http(url)
            .read_checked(
                "file",
                crate::ReadCheck::Compare(tokio::fs::File::open(target).await.unwrap()),
                3,
                &mut |_| ControlFlow::Continue(()),
            )
            .await
            .unwrap();
        assert!(same.is_none());
        let sent = requests.await.unwrap();
        assert!(sent[1].starts_with("GET "));
        assert!(sent[1].to_ascii_lowercase().contains("if-match: \"v1\""));
        assert!(!sent[1].to_ascii_lowercase().contains("range:"));
    }

    #[tokio::test]
    async fn short_download_preserves_destination_and_partial_bytes() {
        let (url, task) = server(vec![
            Reply {
                status: 200,
                headers: "ETag: \"v1\"\r\n",
                body: "abcdef".into(),
            },
            Reply {
                status: 200,
                headers: "ETag: \"v1\"\r\n",
                body: "abc".into(),
            },
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("saved");
        std::fs::write(&target, b"original").unwrap();
        let error = http(url)
            .download("file", &target, &mut |_| ControlFlow::Continue(()))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                TransportError::Verify {
                    expected: 6,
                    actual: 3,
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
        assert_eq!(
            std::fs::read(dir.path().join("saved.filepart")).unwrap(),
            b"abc"
        );
        task.await.unwrap();
    }
    #[tokio::test]
    async fn s3_a_stage_that_will_not_delete_does_not_fail_its_commit() {
        let replies = || {
            vec![
                Reply {
                    status: 200,
                    headers: "ETag: \"source\"\r\n",
                    body: "abc".into(),
                },
                Reply {
                    status: 200,
                    headers: "ETag: \"source\"\r\n",
                    body: "abc".into(),
                },
                Reply {
                    status: 200,
                    headers: "ETag: \"written\"\r\n",
                    body: String::new(),
                },
                Reply {
                    status: 500,
                    headers: "",
                    body: String::new(),
                },
            ]
        };
        let store = |url| S3 {
            http: http(url),
            conditionals: std::sync::atomic::AtomicBool::new(true),
            limits: s3_multipart::Limits::default(),
            complete_conditions: std::sync::Mutex::new([None; 2]),
        };
        let (url, task) = server(replies()).await;
        store(url)
            .commit_upload("f.filepart", "f", false)
            .await
            .expect("the file is in place; the stage is the engine's to tidy");
        assert!(task.await.unwrap()[3].starts_with("DELETE "));

        let (url, task) = server(replies()).await;
        let error = store(url).rename("a", "b").await.unwrap_err();
        assert!(
            SourceKept::is(&error),
            "a rename says the copy was made: {error}"
        );
        task.await.unwrap();
    }
    #[tokio::test]
    async fn s3_late_destination_refusal_keeps_source_and_never_deletes_it() {
        let (url, task) = server(vec![
            Reply {
                status: 200,
                headers: "ETag: \"source\"\r\n",
                body: "old".into(),
            },
            Reply {
                status: 200,
                headers: "ETag: \"source\"\r\n",
                body: "old".into(),
            },
            Reply {
                status: 412,
                headers: "",
                body: String::new(),
            },
        ])
        .await;
        let error = S3 {
            http: http(url),
            conditionals: std::sync::atomic::AtomicBool::new(true),
            limits: s3_multipart::Limits::default(),
            complete_conditions: std::sync::Mutex::new([None; 2]),
        }
        .copy_file("source", "target", Overwrite::No, &mut |_| {
            ControlFlow::Continue(())
        })
        .await
        .unwrap_err();
        assert!(matches!(error, TransportError::Exists { .. }));
        let requests = task.await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[2]
            .to_ascii_lowercase()
            .contains("if-none-match: *"));
        assert!(requests.iter().all(|r| !r.starts_with("DELETE")));
    }
    #[tokio::test]
    async fn s3_ignoring_conditions_fails_before_touching_user_paths() {
        let (url, task) = server(vec![
            Reply {
                status: 200,
                headers: "",
                body: String::new(),
            },
            Reply {
                status: 200,
                headers: "",
                body: String::new(),
            },
            Reply {
                status: 204,
                headers: "",
                body: String::new(),
            },
        ])
        .await;
        let s3 = S3 {
            http: http(url),
            conditionals: std::sync::atomic::AtomicBool::new(false),
            limits: s3_multipart::Limits::default(),
            complete_conditions: std::sync::Mutex::new([None; 2]),
        };
        let error = s3.ensure_conditionals("/user/original").await.unwrap_err();
        assert!(error.downcast_ref::<Unsupported>().is_some());
        let requests = task.await.unwrap();
        assert!(requests.iter().all(|r| r
            .lines()
            .next()
            .unwrap()
            .contains("/user/.owlery-probe-")));
        assert!(!s3.conditionals.load(std::sync::atomic::Ordering::Relaxed));
    }

    fn s3(root: Url) -> S3 {
        S3 {
            http: http(root),
            conditionals: std::sync::atomic::AtomicBool::new(true),
            limits: s3_multipart::Limits::default(),
            complete_conditions: std::sync::Mutex::new([None; 2]),
        }
    }
    fn ok(body: &str) -> Reply {
        Reply {
            status: 200,
            headers: "",
            body: body.into(),
        }
    }

    #[tokio::test]
    async fn multipart_completion_reads_the_body_not_only_the_status() {
        let parts = [(1, "\"a\"".to_owned())];
        // S3 may answer 200, keep the connection alive with whitespace, and
        // only then say the completion failed.
        let (url, _) = server(vec![
            ok("\n \n<Error><Code>InternalError</Code><Message>secret-ish</Message></Error>"),
            ok("<Error><Code>PreconditionFailed</Code></Error>"),
            Reply {
                status: 412,
                headers: "",
                body: String::new(),
            },
            ok("  <CompleteMultipartUploadResult><ETag>\"x-1\"</ETag></CompleteMultipartUploadResult>"),
        ])
        .await;
        let s3 = s3(url);
        let e = s3.complete("/k", "id", &parts, None).await.unwrap_err();
        assert!(!e.to_string().contains("secret-ish"), "{e}");
        let absent = s3_multipart::Condition::Absent;
        for _ in 0..2 {
            assert_eq!(
                s3.complete("/k", "id", &parts, Some(&absent))
                    .await
                    .unwrap(),
                s3_multipart::Completed::Refused
            );
        }
        assert_eq!(
            s3.complete("/k", "id", &parts, None).await.unwrap(),
            s3_multipart::Completed::Done
        );
    }

    #[tokio::test]
    async fn an_ignored_completion_condition_refuses_before_any_user_key() {
        let created = "<InitiateMultipartUploadResult><UploadId>up</UploadId></InitiateMultipartUploadResult>";
        let part = Reply {
            status: 200,
            headers: "ETag: \"p\"\r\n",
            body: String::new(),
        };
        let gone = Reply {
            status: 204,
            headers: "",
            body: String::new(),
        };
        // Probe object, initiate, part, then a completion that *succeeds*
        // despite If-Match naming a version that does not exist.
        let (url, requests) = server(vec![
            ok(""),
            ok(created),
            part,
            ok("<CompleteMultipartUploadResult/>"),
            gone,
            Reply {
                status: 204,
                headers: "",
                body: String::new(),
            },
        ])
        .await;
        let s3 = s3(url);
        let mut progress = |_| ControlFlow::Continue(());
        let e = s3
            .copy_multipart(
                "/src.filepart",
                "/dir/user-file",
                20 * 1024 * 1024,
                "\"src\"",
                &s3_multipart::Condition::Matches("\"theirs\"".into()),
                &mut progress,
            )
            .await
            .unwrap_err();
        assert!(e.to_string().contains("does not enforce conditions"), "{e}");
        let requests = requests.await.unwrap();
        // Everything touched the random probe beside the target; nothing
        // touched the user's key or the source.
        assert_eq!(requests.len(), 6, "{requests:#?}");
        for r in &requests {
            let line = r.lines().next().unwrap();
            assert!(line.contains("/dir/.owlery-probe-"), "{line}");
        }
        assert!(requests[4].starts_with("DELETE ") && requests[4].contains("uploadId=up"));
        assert!(requests[5].starts_with("DELETE ") && !requests[5].contains("uploadId"));
        // Remembered: a second large commit refuses without asking again.
        let again = s3
            .ensure_complete_condition_for_tests(
                "/dir/x",
                &s3_multipart::Condition::Matches("\"t\"".into()),
            )
            .await;
        assert!(again.is_err());
    }

    #[tokio::test]
    async fn a_ranged_put_the_server_did_not_apply_is_never_committed() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("source");
        let total = dav_resume::CHUNK + 10;
        std::fs::write(&local, vec![7u8; usize::try_from(total).unwrap()]).unwrap();
        let (url, requests) = server(vec![
            // The staging file is as long as the record says.
            Reply {
                status: 200,
                headers: "Content-Length: 16777216\r\n",
                body: String::new(),
            },
            // The ranged PUT is "accepted"...
            Reply {
                status: 204,
                headers: "",
                body: String::new(),
            },
            // ...and the file is now just the fragment.
            Reply {
                status: 200,
                headers: "Content-Length: 10\r\n",
                body: String::new(),
            },
        ])
        .await;
        let http = http(url);
        let records = dav_resume::Records::at(dir.path().join("uploads"));
        let stage_url = http.at("/f.filepart", false).unwrap().to_string();
        let identity = dav_resume::Identity::of(&std::fs::metadata(&local).unwrap());
        records
            .save(&dav_resume::Record {
                url: stage_url.clone(),
                local: identity,
                offset: dav_resume::CHUNK,
            })
            .await
            .unwrap();
        let e = http
            .put_chunked(&local, "/f.filepart", &records, &mut |_| {
                ControlFlow::Continue(())
            })
            .await
            .unwrap_err();
        assert!(
            e.to_string().contains("did not apply a ranged upload"),
            "{e}"
        );
        assert_eq!(
            records.load(&stage_url).await,
            None,
            "the record is not trusted again"
        );
        let requests = requests.await.unwrap();
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("content-range: bytes 16777216-16777225/16777226"),
            "{requests:#?}"
        );
    }
}
