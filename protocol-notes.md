# S3, WebDAV and parallel listings

How the HTTP arms in `owlery-transport` behave, and their limits. They were tested against
local servers. No provider has certified them.

## Endpoint identities and credentials

- `Destination::S3(S3Address)`: `s3://ACCESS_KEY_ID@endpoint/bucket?region=REGION`.
  HTTPS is the default and only remote-network mode. `s3+http://` is restricted to
  literal loopback IPs for local MinIO and test servers. Region defaults to
  `us-east-1`. No secret, token, fragment, extra query parameter, or folder below
  the bucket is accepted in the identity. The bucket is the connection root `/`.
- `Destination::WebDav(WebDavAddress)`: `webdavs://user@host/base/path/`, or
  `webdav://` for explicit plaintext. The endpoint path is the connection root `/`.
  `WebDav::connect` accepts HTTPS and loopback HTTP; remote HTTP requires
  `connect_plaintext(address, password, PlaintextWarning::for_host(&address.endpoint))`.
  A warning for a different endpoint fails. A caller must show the actual
  plaintext consent prompt before constructing that warning.
- Both addresses have `parse`, `render`, and `prompt`. Credentials travel in
  constructor arguments: `S3::connect(&address, secret_key)` and
  `WebDav::connect(&address, password)`. There is no ambient AWS credential lookup,
  no URL password, and no STS/session-token support in this first implementation.
- `S3Address::preset(S3Provider, access_key, bucket, location)` supports AWS,
  Cloudflare R2, Backblaze B2, Wasabi, MinIO, and DigitalOcean Spaces. Location
  means region, R2 account ID, or MinIO HTTP(S) origin. These are editable endpoint
  helpers, **not six claims of live provider certification**.

The HTTP client uses native TLS/system trust roots, refuses redirects (including
same-origin redirects, to avoid method/path surprises), sets connect/read timeouts,
and strips URLs from reqwest error chains. HTTP errors expose status codes rather
than echoing untrusted response bodies. SigV4 Authorization is a sensitive header.

## Supported behavior and deliberate limits

Both arms browse, create folders, stream staged uploads, download with conditional
range resume, rename files, and remove files through `Transport`. Listings are
bounded to 16 MiB per XML response and 100,000 entries; S3 paginates every page and
rejects missing/repeated continuation tokens. Unreadable, malformed, out-of-root,
ambiguous, or incomplete listings are errors, never successful partial trees.

The transport retains `<local>.filepart` and `.filepart.http-etag`. For a
queued download the daemon supplies a private path in the destination folder.
A resume must match
origin/path, strong ETag, length, and the exact returned byte range. Otherwise it
starts again. Short bodies cannot replace an existing destination. Completion
rechecks the source ETag before promoting the staged file.

Uploads stream through a bounded 64 KiB producer. Large S3 uploads are multipart and resumable up to 5 TiB, and
large WebDAV uploads resume where the server applies ranged PUTs. Smaller uploads, and
WebDAV servers that refuse ranges, restart from byte zero (`resumed_from=0`). See the
section at the end. Uploaded
bytes stage under `.filepart` before commit. The daemon uses a private upload
stage and passes the version it checked to `commit_upload_with_progress`.

The verified version belongs to the read that produced it. S3 and WebDAV
carry that strong ETag into the final conditional replacement or removal.
A later HEAD may reject a change, but must never supply a new condition
for a different version. If a final request may have succeeded and its
reply is lost, the queue keeps the outcome for review across restarts.

S3 commits relay a conditional GET into a conditional PUT; this deliberately costs
additional relay bytes. Conditions across provider CopyObject implementations are
not assumed. `If-None-Match: *` protects additions and `If-Match` protects existing
destinations throughout the second stream. Source removal also requires If-Match.
Before mutating user objects, each S3 connection verifies conditional creation,
stale replacement, and stale deletion using only a private random
`.owlery-probe-<128-bit random value>` object beside the requested path. Providers
that ignore or refuse a required condition remain browse/download-capable but fail
closed for those mutations. The probe is removed; failed cleanup can leave a
harmless probe object and is not hidden as success. This requires read, write, and
delete permissions for safe commit/rename, not just PutObject permission.

S3 directories are zero-byte prefix markers; removing one deletes only its marker,
never descendants. Nonempty directories are refused; a child racing the check is
still preserved. A nonzero-byte marker is not treated as an empty directory.
File/prefix collisions and unrepresentable keys fail the listing. Directory rename
is not implemented; no tree is silently copied and recursively removed.

WebDAV uses MOVE with `Overwrite: F` for no-clobber, and a tagged destination ETag
condition for replacement. The XML entity tag is verified against HEAD; WsgiDAV's
unquoted XML tags are accepted only after that independent quoted-header check.
Collection replacement is refused. File deletion requires a matching strong ETag.
**Collection deletion is unavailable even when apparently empty**: WebDAV DELETE
is recursive by specification, and a preflight listing cannot prevent a new child
being deleted. Directory moves are also unavailable. Question marks and semicolons
in upload/MOVE paths fail before writing: a real WsgiDAV fixture was found to
unescape Destination before URI parsing, losing the question-mark suffix. UTF-8,
spaces, plus, percent, and hash names are tested through live transfers.

The public API preserves the existing daemon-owned transfer architecture. It does
not silently make FTP/HTTP eligible for unattended automation; the automation's
SFTP-only policy is a separate decision.

## Parallel listings and job authentication

`Transport::list_dirs(&[String]) -> Vec<Result<Vec<Entry>, TransportError>>` returns
one result in input order for every requested directory. SFTP multiplexes at most
four directory handles over its existing SSH/SFTP connection, with no extra SSH
process. HTTP arms also issue at most four concurrent listings. FTP retains a
serial default, since its command connection cannot multiplex. Tree walks
must actually call the batch API to obtain the speedup.

`SystemSsh::connect_for_job(&Target, job_id)` sets `OWLERY_JOB_ID` on the child so
askpass can associate pending prompts with queued work. Ordinary `connect` removes
that inherited variable. The daemon and askpass implement prompt cancellation.

## Testing

The live tests run against local Moto (S3) and WsgiDAV servers on ephemeral loopback ports
with temporary data. They cover staged streaming upload, interrupted and ranged download
resume, UTF-8 and reserved names, no-clobber rename, replacement upload, refusal of
nonempty directories and file deletion.

Reproduce HTTP fixtures with an isolated Python venv containing `moto[server]`,
`wsgidav`, and `cheroot`, then run
`python crates/owlery-transport/tests/http_fixture.py`. Rust live HTTP tests
skip explicitly if the fixture variables are absent. See the additional
checks in `docs/DEVELOPMENT.md` in the source tree for Apache and Garage.
The installed Cheroot/Python 3.14 fixture emits a socket-deallocator traceback after
successful test completion; the test process exits zero and all assertions run.
This is an external fixture shutdown issue, not a claimed clean fixture stderr.

## SMB

Native SMB is not implemented. The rename function in Samba's client library can remove an
existing destination before a retry, which would break Owlery's rule that a failed
replacement keeps the old file. A backend first needs an atomic no-replace and replace
commit. Mounted shares already work in the local pane.

## Primary protocol/provider references checked 2026-09-09

- [WebDAV RFC 4918](https://datatracker.ietf.org/doc/html/rfc4918): multistatus,
  depth, MOVE/Overwrite/If, and mandatory recursive collection DELETE semantics.
- [AWS SigV4 canonical signing](https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sig-v4-header-based-auth.html):
  URI encoding, canonical query/header ordering, and UNSIGNED-PAYLOAD.
- [AWS ListObjectsV2](https://docs.aws.amazon.com/AmazonS3/latest/API/API_ListObjectsV2.html):
  URL-encoded keys and continuation-token pagination.
- [AWS PutObject](https://docs.aws.amazon.com/AmazonS3/latest/API/API_PutObject.html),
  [conditional writes](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html),
  [DeleteObject](https://docs.aws.amazon.com/en_en/AmazonS3/latest/API/API_DeleteObject.html):
  conditional creation, replacement, and deletion.
- [R2 S3 API compatibility](https://developers.cloudflare.com/r2/api/s3/api/):
  account endpoint, `auto` region and per-operation compatibility differences.
- [Backblaze S3 API](https://www.backblaze.com/docs/cloud-storage-call-the-s3-compatible-api):
  region-specific endpoint spelling.
- [Wasabi service URLs](https://docs.wasabi.com/docs/service-urls-for-wasabis-storage-regions):
  region-specific endpoint spelling.
- [DigitalOcean Spaces API](https://docs.digitalocean.com/reference/api/spaces/):
  region-specific S3 endpoint and key-pair authentication.

## Pacing, cancellation and credentials

- An invalid enabled bandwidth schedule pauses transfers, even when `pause_outside` is
  false, and describes the invalid configuration.
- A pacing wait rechecks cap changes and daily-window pauses every 25 ms.
- S3 relay bytes have explicit `upload_with_commit_progress`,
  `commit_upload_with_progress` and `rename_with_progress` hooks. Each relay
  reports both read and write legs through bounded 64 KiB chunks. The engine
  charges the same per-host limiter and observes cancellation and window pauses.
  Relay progress does not inflate an upload's file size or completed-byte count.
  Cancelling a guarded relay keeps a paused private stage.
- Interactive and automation tree walks bound the **entire retained prefetch
  cache** to four results.
- `Secrets::provide` prunes abandoned requests under its lock and only caches or stores
  an answer delivered to a live waiter. A late answer cannot recreate a cancelled
  request or unlock the vault.

## Resumable uploads: S3 multipart and WebDAV ranges — 2026-11-02

**S3** (`http_store/s3_multipart.rs`). A staged upload above 16 MiB goes to
`<name>.filepart` as a multipart upload with 8 MiB parts (larger when 10,000 parts
would not cover the file). A retry lists unfinished uploads at exactly that key, takes
the run of parts from part 1 whose sizes match the plan, and reuses each only if its
ETag equals the MD5 of the same local range. The first mismatch ends the reuse. Other
unfinished uploads at that private key are aborted as superseded attempts. A finished
stage whose multipart ETag matches the local file is not sent again. SSE-KMS/SSE-C
buckets, whose part ETags are not MD5s, upload again instead of resuming. A cancelled
job aborts its unfinished upload (`Transport::discard_partial_upload`). A failed or
paused job removed later is remembered in the queue file (`queue::Abandoned`, at most
256) and discarded the next time the daemon holds a session to that host, never by
opening one just for that; a name a queued job still stages under is left alone. Until
then, or if the host is never used again, the parts stay (or a lifecycle rule removes
them).

Commits above 5 GiB relay in parts, each a conditional ranged GET of the stage, and
complete under `If-None-Match: *` or `If-Match`. Each condition is probed separately on
a random probe first; a server that ignores it refuses the commit. A failed commit
aborts its own upload and is not resumable. CompleteMultipartUpload's body decides the
outcome, since S3 can answer 200 and then report an error.

Observed on 2026-11-02: moto 5.2.5 enforces `If-None-Match` on completion and ignores
`If-Match`, and names its ListParts root `ListPartsResponse` (AWS documents
`ListPartsResult`; both are accepted). Garage 2.4.1 enforces no conditional write at
all, so Owlery stages and resumes there but never commits.

**WebDAV** (`http_store/dav_resume.rs`). Above 16 MiB, each connection first probes
a random file: a PUT, then two ranged PUTs (one inside, one past the end), then a read
back. Only the exact bytes count as support. Apache 2.4.69 mod_dav passes. WsgiDAV
4.3 answers 400, and by their sources nginx answers 501 and SabreDAV 400; those get one
plain PUT as before. Supported uploads go in 16 MiB ranged PUTs. After each one the
server's length is checked and the offset is written to a local record in
`$XDG_STATE_HOME/owlery/uploads/` with the local file's device, inode, size,
mtime and ctime, including nanoseconds.
A retry resumes only if all of those still match and the staging file covers the
offset. The server's ETag is not used, because a cut-off chunk legitimately changes it.

**Apache's weak ETags.** Apache marks an ETag weak for the first second after a write.
Every guarded WebDAV operation needs a strong one, so download, delete and replace
failed right after an upload. HEAD and single-entry PROPFIND now ask once more after
1.1 s when the tag is weak; a tag still weak is refused as before.

Validation: `http_fixture.py` with `OWLERY_TEST_HTTPD` (Apache) passes all nine live
tests; Garage passes the unguarded-server test. Each guard was removed in turn and its
test failed.
