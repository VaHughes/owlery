// SPDX-License-Identifier: GPL-3.0-or-later
//! Disabled-by-default loopback MCP server. The local D-Bus management surface
//! is deliberately absent from MCP, and its methods that share or approve
//! answer only Owlery's window (`caller`), so an agent cannot grant or approve
//! itself through either — short of attacking the daemon, which no check made
//! between processes of one user can prevent.
//! Implements JSON responses for MCP Streamable HTTP 2025-06-18; GET/SSE is
//! optional and returns 405. Prior art: faro's explicit session opt-in model.
use crate::{
    commands::{self, Command, Commands, ResultView},
    profiles::Bookmark,
};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    io::Write,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{oneshot, Mutex};
const VERSION: &str = "2025-06-18";
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    pub profile: Bookmark,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingView {
    pub id: String,
    pub session: String,
    pub command: Command,
    pub created: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct View {
    pub enabled: bool,
    pub endpoint: Option<String>,
    pub grants: Vec<Grant>,
    pub pending: Vec<PendingView>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Started {
    pub endpoint: String,
    pub token: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: String,
    pub session: String,
    pub profile: String,
    pub command: Command,
    pub timestamp: u64,
    pub event: String,
    pub message: String,
    pub jobs: Vec<u64>,
}
struct Pending {
    view: PendingView,
    answer: oneshot::Sender<Result<ResultView, String>>,
    profile: Bookmark,
}
struct McpSession {
    ready: bool,
    /// Request ids already answered, so a command cannot be replayed. The
    /// most recent [`SEEN_WINDOW`], oldest first in `order`: a hard cap here
    /// refused every call after the 4,096th of a session (2026-12-09).
    seen: HashSet<String>,
    order: std::collections::VecDeque<String>,
    last_used: std::time::Instant,
}

/// How many recent request ids a session remembers for replay protection.
const SEEN_WINDOW: usize = 4096;

/// Sessions kept at once. Past this the least recently used is dropped, so an
/// agent that starts a new session on every launch is not refused on its
/// thirty-third (2026-12-09).
const MAX_CLIENTS: usize = 32;
#[derive(Default)]
struct Inner {
    token: Option<String>,
    endpoint: Option<String>,
    stop: Option<oneshot::Sender<()>>,
    grants: BTreeMap<String, Grant>,
    pending: BTreeMap<String, Pending>,
    clients: BTreeMap<String, McpSession>,
}
type Tracked = BTreeMap<String, (PendingView, Vec<u64>)>;

#[derive(Clone)]
pub struct Bridge {
    commands: Commands,
    path: PathBuf,
    inner: Arc<Mutex<Inner>>,
    audit_lock: Arc<Mutex<()>>,
    tracked: Arc<Mutex<Tracked>>,
}
impl Bridge {
    pub fn new(commands: Commands, path: PathBuf) -> Result<Self, String> {
        // No listener and no opt-ins survive construction or daemon restart.
        Ok(Self {
            commands,
            path,
            inner: Arc::default(),
            audit_lock: Arc::default(),
            tracked: Arc::default(),
        })
    }
    /// Observe accepted queue work even while the HTTP bridge is disabled.
    /// Call only after the daemon has claimed its D-Bus name: the constructor
    /// never writes, and a second daemon must not append duplicate outcomes.
    pub async fn run(self) {
        let restored = {
            let _guard = self.audit_lock.lock().await;
            read_tracked(&self.path)
        };
        match restored {
            Ok(restored) => self.tracked.lock().await.extend(restored),
            Err(error) => tracing::error!(%error, "could not recover agent audit outcomes"),
        }
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            tick.tick().await;
            self.record_finished().await;
        }
    }
    async fn record_finished(&self) {
        let tracked = self.tracked.lock().await.clone();
        for (id, (view, ids)) in tracked {
            let jobs = self.commands.job_views(&ids).await;
            if jobs.iter().any(|job| {
                job.as_ref()
                    .is_some_and(|j| j.state != "done" && !(j.state == "failed" && !j.will_retry))
            }) {
                continue;
            }
            let message = ids.iter().zip(jobs).map(|(id,job)|match job {
                Some(job) if job.state == "done" => format!("Job {id}: completed"),
                Some(job) => format!("Job {id}: {} — {}", job.state, job.detail),
                None => format!("Job {id}: no longer in the queue; completion is unknown, inspect operation history"),
            }).collect::<Vec<_>>().join("\n");
            if self
                .audit(&view, "transfer_finished", &message, &ids)
                .await
                .is_ok()
            {
                self.tracked.lock().await.remove(&id);
            }
        }
    }
    pub async fn view(&self) -> View {
        let inner = self.inner.lock().await;
        View {
            enabled: inner.token.is_some(),
            endpoint: inner.endpoint.clone(),
            grants: inner.grants.values().cloned().collect(),
            pending: inner.pending.values().map(|p| p.view.clone()).collect(),
        }
    }
    pub async fn enable(&self) -> Result<Started, String> {
        let mut inner = self.inner.lock().await;
        if inner.token.is_some() {
            return Err("bridge already enabled; disable it to rotate the bearer token".into());
        }
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| e.to_string())?;
        let endpoint = format!(
            "http://127.0.0.1:{}/mcp",
            listener.local_addr().map_err(|e| e.to_string())?.port()
        );
        let token = commands::nonce()?;
        let (stop, stopped) = oneshot::channel();
        inner.token = Some(token.clone());
        inner.endpoint = Some(endpoint.clone());
        inner.stop = Some(stop);
        let app = Router::new()
            .route("/mcp", post(http).delete(end_session))
            .layer(DefaultBodyLimit::max(64 * 1024))
            .with_state(self.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await;
        });
        Ok(Started { endpoint, token })
    }
    pub async fn disable(&self) -> Result<(), String> {
        let pending = {
            let mut inner = self.inner.lock().await;
            inner.token = None;
            inner.endpoint = None;
            inner.grants.clear();
            inner.clients.clear();
            if let Some(stop) = inner.stop.take() {
                let _ = stop.send(());
            }
            std::mem::take(&mut inner.pending)
        };
        for (_, p) in pending {
            let _ = self.audit(&p.view, "revoked", "bridge disabled", &[]).await;
            let _ = p.answer.send(Err("bridge disabled".into()));
        }
        Ok(())
    }
    pub async fn grant(&self, profile: &str) -> Result<Grant, String> {
        let profile = self.commands.profile(profile)?;
        self.grant_profile(profile).await
    }
    async fn grant_profile(&self, profile: Bookmark) -> Result<Grant, String> {
        // The management UI promises SFTP-only access. Enforce that promise
        // here too, including calls made directly through D-Bus.
        let target = owlery_transport::Target {
            host: profile.host.clone(),
            config_file: None,
        };
        if !matches!(
            target.destination().map_err(|e| e.to_string())?,
            owlery_transport::Destination::Ssh(_)
        ) {
            return Err("Agent Bridge can share only saved SFTP sessions.".into());
        }
        let mut inner = self.inner.lock().await;
        if inner.token.is_none() {
            return Err("enable the bridge first".into());
        }
        if inner.grants.len() >= 32 {
            return Err("at most 32 sessions may be shared".into());
        }
        let grant = Grant {
            id: commands::nonce()?,
            profile,
        };
        inner.grants.insert(grant.id.clone(), grant.clone());
        Ok(grant)
    }
    pub async fn revoke(&self, id: &str) -> Result<(), String> {
        let pending = {
            let mut inner = self.inner.lock().await;
            if inner.grants.remove(id).is_none() {
                return Err("session not found".into());
            }
            let ids: Vec<_> = inner
                .pending
                .iter()
                .filter(|(_, p)| p.view.session == id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| inner.pending.remove(&id))
                .collect::<Vec<_>>()
        };
        for p in pending {
            let _ = self
                .audit(&p.view, "revoked", "session no longer shared", &[])
                .await;
            let _ = p.answer.send(Err("session no longer shared".into()));
        }
        Ok(())
    }
    pub async fn decide(&self, id: &str, allow: bool, replace: bool) -> Result<(), String> {
        let pending = {
            let mut inner = self.inner.lock().await;
            let pending = inner
                .pending
                .remove(id)
                .ok_or("request expired or already decided")?;
            if !inner.grants.contains_key(&pending.view.session) {
                return Err("session is no longer shared".into());
            }
            pending
        };
        if !allow {
            let logged = self
                .audit(&pending.view, "denied", "user denied command", &[])
                .await;
            let _ = pending.answer.send(Err("user denied command".into()));
            return logged;
        }
        if let Err(error) = self
            .audit(
                &pending.view,
                "approved",
                "user approved this exact command",
                &[],
            )
            .await
        {
            let _ = pending.answer.send(Err(error.clone()));
            return Err(error);
        }
        // Approval is single-use, removed before the first await. A second click
        // or replay cannot enqueue the same command again.
        let result = tokio::time::timeout(Duration::from_secs(60), async {
            let preview = self
                .commands
                .prepare_for(pending.view.command.clone(), pending.profile)
                .await?;
            self.commands.execute(&preview.id, replace).await
        })
        .await
        .unwrap_or_else(|_| {
            Err("command timed out while planning; no approval can be reused".into())
        });
        let (event, message, jobs) = match &result {
            Ok(r) => ("completed", r.message.clone(), r.jobs.clone()),
            Err(e) => ("failed", e.clone(), Vec::new()),
        };
        let logged = self.audit(&pending.view, event, &message, &jobs).await;
        if !jobs.is_empty() {
            self.tracked
                .lock()
                .await
                .insert(pending.view.id.clone(), (pending.view.clone(), jobs));
        }
        let outcome = result.as_ref().map(|_| ()).map_err(Clone::clone);
        let _ = pending.answer.send(result);
        logged?;
        outcome
    }
    async fn submit(&self, session: &str, command: Command) -> Result<ResultView, String> {
        let (view, receive) = {
            let mut inner = self.inner.lock().await;
            if inner.pending.len() >= 32 {
                return Err("too many commands waiting for approval".into());
            }
            let grant = inner
                .grants
                .get(session)
                .ok_or("session has not been shared by the user")?
                .clone();
            if command.profile() != grant.profile.name {
                return Err("command is outside the shared profile".into());
            }
            let view = PendingView {
                id: commands::nonce()?,
                session: session.into(),
                command,
                created: now(),
            };
            let (answer, receive) = oneshot::channel();
            inner.pending.insert(
                view.id.clone(),
                Pending {
                    view: view.clone(),
                    answer,
                    profile: grant.profile,
                },
            );
            (view, receive)
        };
        if let Err(e) = self
            .audit(&view, "requested", "waiting for per-command approval", &[])
            .await
        {
            self.inner.lock().await.pending.remove(&view.id);
            return Err(e);
        }
        let mut receive = receive;
        match tokio::time::timeout(Duration::from_secs(180), &mut receive).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("approval expired or bridge closed".into()),
            Err(_) => {
                let removed = self.inner.lock().await.pending.remove(&view.id);
                if removed.is_some() {
                    self.audit(&view, "expired", "approval timed out", &[])
                        .await?;
                    return Err("approval expired or bridge closed".into());
                }
                // Not pending, so `decide` has it: approved just before the
                // deadline and now running. Telling the agent it expired while
                // its command went ahead invited a retry that did it twice
                // (2026-12-09). `decide` bounds its own work, so this ends.
                receive
                    .await
                    .unwrap_or_else(|_| Err("approval expired or bridge closed".into()))
            }
        }
    }
    async fn audit(
        &self,
        view: &PendingView,
        event: &str,
        message: &str,
        jobs: &[u64],
    ) -> Result<(), String> {
        use std::os::unix::fs::OpenOptionsExt;
        let _guard = self.audit_lock.lock().await;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("audit log must not be a symlink".into());
        }
        let entry = AuditEntry {
            id: view.id.clone(),
            session: view.session.clone(),
            profile: view.command.profile().into(),
            command: view.command.clone(),
            timestamp: now(),
            event: event.into(),
            message: message.into(),
            jobs: jobs.to_vec(),
        };
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .mode(0o600)
            .open(&self.path)
            .map_err(|e| e.to_string())?;
        // Start on a line of our own, as the journal does: a write torn by a
        // full disk ends without its newline, and the next entry appended
        // straight after it joined the two into one unreadable line.
        let after_torn = {
            use std::io::{Read as _, Seek as _, SeekFrom};
            let len = file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
            len > 0 && {
                let mut last = [0u8];
                file.seek(SeekFrom::End(-1)).map_err(|e| e.to_string())?;
                file.read_exact(&mut last).map_err(|e| e.to_string())?;
                last[0] != b'\n'
            }
        };
        let mut line = if after_torn { vec![b'\n'] } else { Vec::new() };
        line.extend(serde_json::to_vec(&entry).map_err(|e| e.to_string())?);
        line.push(b'\n');
        file.write_all(&line)
            .and_then(|_| file.sync_data())
            .map_err(|e| format!("cannot persist agent audit: {e}"))
    }
    pub async fn audit_entries(&self, limit: u32) -> Result<Vec<AuditEntry>, String> {
        let _guard = self.audit_lock.lock().await;
        let file = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.to_string()),
        };
        let mut lines = std::collections::VecDeque::new();
        let cap = limit.min(1000) as usize;
        if cap == 0 {
            return Ok(Vec::new());
        }
        for entry in audit_lines(file) {
            lines.push_back(entry);
            if lines.len() > cap {
                lines.pop_front();
            }
        }
        Ok(lines.into_iter().rev().collect())
    }
}
fn read_tracked(path: &std::path::Path) -> Result<Tracked, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error.to_string()),
    };
    let mut tracked = BTreeMap::new();
    for entry in audit_lines(file) {
        if entry.event == "completed" && !entry.jobs.is_empty() {
            tracked.insert(
                entry.id.clone(),
                (
                    PendingView {
                        id: entry.id,
                        session: entry.session,
                        command: entry.command,
                        created: entry.timestamp,
                    },
                    entry.jobs,
                ),
            );
        } else if entry.event == "transfer_finished" {
            tracked.remove(&entry.id);
        }
    }
    Ok(tracked)
}
/// Every audit entry that can be read, skipping the ones that cannot.
///
/// One torn line used to make the whole log "corrupt": the review screen
/// showed nothing, and at startup every outcome still being tracked was
/// dropped (2026-12-09). A torn line costs that line.
fn audit_lines(file: std::fs::File) -> impl Iterator<Item = AuditEntry> {
    use std::io::BufRead as _;
    std::io::BufReader::new(file)
        .split(b'\n')
        .map_while(Result::ok)
        .filter(|line| !line.is_empty())
        .filter_map(|line| match serde_json::from_slice(&line) {
            Ok(entry) => Some(entry),
            Err(e) => {
                tracing::warn!("skipped an unreadable line in the agent audit log: {e}");
                None
            }
        })
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn auth(headers: &HeaderMap, token: &str, endpoint: &str) -> bool {
    let supplied = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    let same = supplied.len() == token.len()
        && supplied
            .bytes()
            .zip(token.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0;
    // Browser origins must exactly name this listener. Absent Origin is normal
    // for native MCP clients; Host is checked as well to reject DNS rebinding.
    let origin = endpoint.trim_end_matches("/mcp");
    same && headers
        .get("origin")
        .is_none_or(|v| v.to_str().ok() == Some(origin))
        && headers.get("host").and_then(|v| v.to_str().ok()) == origin.strip_prefix("http://")
}
fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
fn json_response(value: Value) -> Response {
    axum::Json(value).into_response()
}
/// `DELETE /mcp`: the client is done with its session (MCP's own way to say
/// so). Answered only with the bridge's token, like everything else here.
async fn end_session(State(bridge): State<Bridge>, headers: HeaderMap) -> Response {
    let mut inner = bridge.inner.lock().await;
    if !inner
        .token
        .as_deref()
        .zip(inner.endpoint.as_deref())
        .is_some_and(|(token, endpoint)| auth(&headers, token, endpoint))
    {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let session = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if inner.clients.remove(session).is_some() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn http(State(bridge): State<Bridge>, headers: HeaderMap, body: Bytes) -> Response {
    {
        let inner = bridge.inner.lock().await;
        if !inner
            .token
            .as_deref()
            .zip(inner.endpoint.as_deref())
            .is_some_and(|(token, endpoint)| auth(&headers, token, endpoint))
        {
            return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
        }
    }
    if headers
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .is_none_or(|h| {
            !h.split(';')
                .next()
                .is_some_and(|v| v.trim() == "application/json")
        })
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let accepted = headers
        .get("accept")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if !accepted.contains("application/json") || !accepted.contains("text/event-stream") {
        return StatusCode::NOT_ACCEPTABLE.into_response();
    }
    if headers
        .get("mcp-protocol-version")
        .is_some_and(|v| v.to_str().ok() != Some(VERSION))
    {
        return (StatusCode::BAD_REQUEST, "unsupported MCP protocol version").into_response();
    }
    let message: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return json_response(rpc_error(Value::Null, -32700, "invalid JSON")),
    };
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || !message.is_object() {
        return json_response(rpc_error(Value::Null, -32600, "invalid JSON-RPC request"));
    }
    let id = message.get("id").cloned();
    if id
        .as_ref()
        .is_some_and(|id| !id.is_string() && !id.is_number())
    {
        return json_response(rpc_error(Value::Null, -32600, "invalid request id"));
    }
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    if method == "initialize" {
        let params = &message["params"];
        if !params["protocolVersion"].is_string()
            || !params["capabilities"].is_object()
            || !params["clientInfo"]["name"].is_string()
            || !params["clientInfo"]["version"].is_string()
        {
            return json_response(rpc_error(
                id.unwrap_or(Value::Null),
                -32602,
                "initialize needs protocolVersion, capabilities and clientInfo",
            ));
        }
        let Some(id) = id else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let mut inner = bridge.inner.lock().await;
        while inner.clients.len() >= MAX_CLIENTS {
            let Some(oldest) = inner
                .clients
                .iter()
                .min_by_key(|(_, c)| c.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            inner.clients.remove(&oldest);
        }
        let session = match commands::nonce() {
            Ok(s) => s,
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
        inner.clients.insert(
            session.clone(),
            McpSession {
                ready: false,
                seen: HashSet::new(),
                order: std::collections::VecDeque::new(),
                last_used: std::time::Instant::now(),
            },
        );
        let mut response = json_response(
            json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":VERSION,"capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"owlery","version":env!("CARGO_PKG_VERSION")},"instructions":"Every file command waits for approval in Owlery. Only explicitly shared sessions are available. Changes use Owlery's queue and snapshots."}}),
        );
        response
            .headers_mut()
            .insert("mcp-session-id", session.parse().expect("hex header"));
        return response;
    }
    let session = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    {
        let mut inner = bridge.inner.lock().await;
        let Some(client) = inner.clients.get_mut(session) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        client.last_used = std::time::Instant::now();
        if method == "notifications/initialized" && id.is_none() {
            client.ready = true;
            return StatusCode::ACCEPTED.into_response();
        }
        if !client.ready {
            return json_response(rpc_error(
                id.unwrap_or(Value::Null),
                -32000,
                "initialize first",
            ));
        }
        if let Some(id) = &id {
            let key = id.to_string();
            if !client.seen.insert(key.clone()) {
                return json_response(rpc_error(
                    id.clone(),
                    -32600,
                    "request id was already used; commands cannot be replayed",
                ));
            }
            client.order.push_back(key);
            if client.order.len() > SEEN_WINDOW {
                if let Some(old) = client.order.pop_front() {
                    client.seen.remove(&old);
                }
            }
        }
    }
    let Some(id) = id else {
        return if method.starts_with("notifications/") {
            StatusCode::ACCEPTED.into_response()
        } else {
            StatusCode::BAD_REQUEST.into_response()
        };
    };
    let result = match method {
        "ping" => json!({}),
        "tools/list" => {
            json!({"tools":[{"name":"owlery_command","description":"Run a command within a session explicitly shared by the user. Every invocation, including reads and dry runs, waits for approval in Owlery. Copy/move use files within the saved local root, and relative remote paths. Sync is always a dry run. Returns queue job IDs for mutations; queued is not a claim that transfer finished.","inputSchema":{"type":"object","properties":{"session":{"type":"string"},"command":{"type":"object","properties":{"op":{"type":"string","enum":["list","copy","move","delete","sync"]},"profile":{"type":"string"},"path":{"type":"string"},"local":{"type":"string"},"remote":{"type":"string"},"direction":{"type":"string","enum":["upload","download"]},"excludes":{"type":"array","items":{"type":"string"}},"mirror":{"type":"boolean"}},"required":["op","profile"],"additionalProperties":false}},"required":["session","command"],"additionalProperties":false}}]})
        }
        "tools/call" => {
            let params = &message["params"];
            if params["name"] != "owlery_command" {
                return json_response(rpc_error(id, -32602, "unknown tool"));
            }
            let arguments = &params["arguments"];
            let Some(session) = arguments["session"].as_str() else {
                return json_response(rpc_error(id, -32602, "session is required"));
            };
            let command = match serde_json::from_value::<Command>(arguments["command"].clone()) {
                Ok(c) => c,
                Err(e) => return json_response(rpc_error(id, -32602, &e.to_string())),
            };
            match bridge.submit(session, command).await {
                Ok(result) => {
                    json!({"content":[{"type":"text","text":serde_json::to_string(&result).unwrap_or_default()}],"isError":false})
                }
                Err(error) => json!({"content":[{"type":"text","text":error}],"isError":true}),
            }
        }
        _ => return json_response(rpc_error(id, -32601, "method not found")),
    };
    json_response(json!({"jsonrpc":"2.0","id":id,"result":result}))
}
pub struct BridgeService(pub Bridge);
#[zbus::interface(name = "io.owlery.Bridge1")]
impl BridgeService {
    async fn status(&self) -> zbus::fdo::Result<String> {
        encode(self.0.view().await)
    }
    async fn enable(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        // Only the window: an agent with a shell must not be able to share a
        // session with itself or approve its own command from `busctl`.
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        encode(self.0.enable().await.map_err(zbus::fdo::Error::Failed)?)
    }
    async fn disable(&self) -> zbus::fdo::Result<()> {
        self.0.disable().await.map_err(zbus::fdo::Error::Failed)
    }
    async fn grant(
        &self,
        profile: &str,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        // Only the window: an agent with a shell must not be able to share a
        // session with itself or approve its own command from `busctl`.
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        encode(
            self.0
                .grant(profile)
                .await
                .map_err(zbus::fdo::Error::Failed)?,
        )
    }
    async fn revoke(&self, id: &str) -> zbus::fdo::Result<()> {
        self.0.revoke(id).await.map_err(zbus::fdo::Error::Failed)
    }
    async fn decide(
        &self,
        id: &str,
        allow: bool,
        replace: bool,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        // Only the window: an agent with a shell must not be able to share a
        // session with itself or approve its own command from `busctl`.
        crate::caller::check(conn, &header, crate::caller::Allowed::Window).await?;
        self.0
            .decide(id, allow, replace)
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    async fn audit(&self, limit: u32) -> zbus::fdo::Result<String> {
        encode(
            self.0
                .audit_entries(limit)
                .await
                .map_err(zbus::fdo::Error::Failed)?,
        )
    }
}
fn encode(value: impl Serialize) -> zbus::fdo::Result<String> {
    serde_json::to_string(&value).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bearer_origin_and_host_are_all_checked() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer correct".parse().unwrap());
        headers.insert("host", "127.0.0.1:1234".parse().unwrap());
        let endpoint = "http://127.0.0.1:1234/mcp";
        assert!(auth(&headers, "correct", endpoint));
        assert!(!auth(&headers, "wrong", endpoint));
        headers.insert("origin", "https://evil.example".parse().unwrap());
        assert!(!auth(&headers, "correct", endpoint));
        headers.insert("origin", "http://127.0.0.1:1234".parse().unwrap());
        assert!(auth(&headers, "correct", endpoint));
        headers.insert("host", "evil.example".parse().unwrap());
        assert!(!auth(&headers, "correct", endpoint));
    }
}

#[cfg(test)]
mod security_tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, Bridge) {
        let dir = tempfile::tempdir().unwrap();
        let deps = crate::engine::Deps {
            queue: Arc::new(Mutex::new(crate::queue::Queue::new())),
            path: dir.path().join("queue.json"),
            ssh_config: None,
            wake: Arc::default(),
            announce: Arc::default(),
            secrets: crate::secrets::Secrets::new(),
            journal: Arc::new(Mutex::new(crate::journal::Journal::open(
                dir.path().join("journal.json"),
            ))),
            snapshots: crate::snapshot::Store::new(dir.path().join("snapshots")),
            emitter: None,
        };
        let bridge = Bridge::new(Commands::new(deps), dir.path().join("audit.jsonl")).unwrap();
        (dir, bridge)
    }
    async fn grant(bridge: &Bridge) -> String {
        let grant = Grant {
            id: "shared".into(),
            profile: Bookmark {
                name: "test".into(),
                host: "unused".into(),
                local: "/nonexistent/owlery-test-root".into(),
                remote: "/safe".into(),
            },
        };
        bridge
            .inner
            .lock()
            .await
            .grants
            .insert(grant.id.clone(), grant.clone());
        grant.id
    }
    fn command() -> Command {
        Command::List {
            profile: "test".into(),
            path: String::new(),
        }
    }
    async fn pending(bridge: &Bridge) -> PendingView {
        for _ in 0..100 {
            if let Some(p) = bridge.view().await.pending.first() {
                return p.clone();
            }
            tokio::task::yield_now().await;
        }
        panic!("approval did not appear");
    }
    #[tokio::test]
    async fn disabled_by_default_and_tokens_rotate() {
        let (_dir, bridge) = fixture();
        assert!(!bridge.view().await.enabled);
        let first = bridge.enable().await.unwrap();
        assert!(first.endpoint.starts_with("http://127.0.0.1:"));
        assert!(bridge.enable().await.is_err());
        bridge.disable().await.unwrap();
        assert!(bridge.view().await.grants.is_empty());
        let second = bridge.enable().await.unwrap();
        assert_ne!(first.token, second.token);
        bridge.disable().await.unwrap();
    }
    #[tokio::test]
    async fn sharing_refuses_non_sftp_profiles_before_creating_a_grant() {
        let (_dir, bridge) = fixture();
        bridge.enable().await.unwrap();
        for host in [
            "ftp://user@example.com",
            " FTPS://user@example.com ",
            "s3://KEY@s3.example.com/bucket",
            "webdavs://user@example.com/dav/",
        ] {
            assert!(
                bridge
                    .grant_profile(Bookmark {
                        name: "test".into(),
                        host: host.into(),
                        local: "/tmp".into(),
                        remote: "/".into(),
                    })
                    .await
                    .is_err(),
                "shared {host}"
            );
            assert!(bridge.view().await.grants.is_empty());
        }
        assert!(bridge
            .grant_profile(Bookmark {
                name: "test".into(),
                host: "ssh-alias".into(),
                local: "/tmp".into(),
                remote: "/".into(),
            })
            .await
            .is_ok());
        bridge.disable().await.unwrap();
    }
    #[tokio::test]
    async fn no_session_no_command_and_no_approval_no_io() {
        let (_dir, bridge) = fixture();
        assert!(bridge.submit("not-shared", command()).await.is_err());
        let id = grant(&bridge).await;
        let b = bridge.clone();
        let task = tokio::spawn(async move { b.submit(&id, command()).await });
        let request = pending(&bridge).await;
        assert!(!task.is_finished());
        bridge.decide(&request.id, false, false).await.unwrap();
        assert!(task.await.unwrap().unwrap_err().contains("denied"));
        assert!(bridge.decide(&request.id, true, true).await.is_err());
        let audit = bridge.audit_entries(10).await.unwrap();
        assert!(audit.iter().any(|a| a.event == "denied"));
        assert!(!audit.iter().any(|a| a.event == "approved"));
    }
    #[tokio::test]
    async fn approval_is_consumed_even_when_execution_fails() {
        let (_dir, bridge) = fixture();
        let id = grant(&bridge).await;
        let b = bridge.clone();
        let task = tokio::spawn(async move { b.submit(&id, command()).await });
        let request = pending(&bridge).await;
        assert!(bridge.decide(&request.id, true, false).await.is_err());
        assert!(task.await.unwrap().is_err());
        assert!(bridge.decide(&request.id, true, false).await.is_err());
        let audit = bridge.audit_entries(10).await.unwrap();
        assert!(audit.iter().any(|a| a.event == "approved"));
        assert!(audit.iter().any(|a| a.event == "failed"));
    }
    #[tokio::test]
    async fn revocation_rejects_pending_work() {
        let (_dir, bridge) = fixture();
        let id = grant(&bridge).await;
        let b = bridge.clone();
        let task = tokio::spawn(async move { b.submit("shared", command()).await });
        let request = pending(&bridge).await;
        bridge.revoke(&id).await.unwrap();
        assert!(task.await.unwrap().is_err());
        assert!(bridge.decide(&request.id, true, true).await.is_err());
    }
    #[tokio::test]
    async fn a_torn_audit_line_costs_that_line_and_no_more() {
        // A full disk tore one write; the next entry used to join onto it,
        // and from then on the whole log read as corrupt (2026-12-09).
        let (dir, bridge) = fixture();
        grant(&bridge).await;
        let path = dir.path().join("audit.jsonl");
        let b = bridge.clone();
        let task = tokio::spawn(async move { b.submit("shared", command()).await });
        let first = pending(&bridge).await;
        assert!(bridge.decide(&first.id, false, false).await.is_ok());
        let _ = task.await;
        let before = bridge.audit_entries(100).await.unwrap().len();
        assert!(before >= 2, "requested and denied");

        let mut torn = std::fs::read(&path).unwrap();
        torn.extend_from_slice(br#"{"id":"half-writ"#);
        std::fs::write(&path, torn).unwrap();

        let b = bridge.clone();
        let task = tokio::spawn(async move { b.submit("shared", command()).await });
        let second = pending(&bridge).await;
        assert!(bridge.decide(&second.id, false, false).await.is_ok());
        let _ = task.await;
        let after = bridge.audit_entries(100).await.expect("still readable");
        assert_eq!(
            after.len(),
            before + 2,
            "both new entries, the torn one skipped"
        );
        assert!(read_tracked(&path).is_ok());
    }

    #[tokio::test]
    async fn audit_failure_prevents_approval_and_disk_modes_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, bridge) = fixture();
        grant(&bridge).await;
        let b = bridge.clone();
        let task = tokio::spawn(async move { b.submit("shared", command()).await });
        let request = pending(&bridge).await;
        // Wait for the requested event before replacing the log with an invalid target.
        while !dir.path().join("audit.jsonl").exists() {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            std::fs::metadata(dir.path().join("audit.jsonl"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        std::fs::remove_file(dir.path().join("audit.jsonl")).unwrap();
        std::fs::create_dir(dir.path().join("audit.jsonl")).unwrap();
        assert!(bridge.decide(&request.id, true, true).await.is_err());
        assert!(task.await.unwrap().is_err());
    }
    fn headers(started: &Started) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", started.token).parse().unwrap(),
        );
        headers.insert(
            "host",
            started
                .endpoint
                .trim_start_matches("http://")
                .trim_end_matches("/mcp")
                .parse()
                .unwrap(),
        );
        headers.insert("content-type", "application/json".parse().unwrap());
        headers.insert(
            "accept",
            "application/json, text/event-stream".parse().unwrap(),
        );
        headers
    }
    async fn request(bridge: &Bridge, headers: HeaderMap, message: Value) -> Response {
        http(
            State(bridge.clone()),
            headers,
            Bytes::from(message.to_string()),
        )
        .await
    }
    #[tokio::test]
    async fn mcp_requires_auth_initialization_and_rejects_request_replay() {
        let (_dir, bridge) = fixture();
        let started = bridge.enable().await.unwrap();
        assert_eq!(
            request(&bridge, HeaderMap::new(), json!({})).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let mut headers = headers(&started);
        let initialized=request(&bridge,headers.clone(),json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":VERSION,"capabilities":{},"clientInfo":{"name":"test","version":"1"}}})).await;
        assert_eq!(initialized.status(), StatusCode::OK);
        headers.insert(
            "mcp-session-id",
            initialized.headers()["mcp-session-id"].clone(),
        );
        let early = request(
            &bridge,
            headers.clone(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .await;
        let value: Value = serde_json::from_slice(
            &axum::body::to_bytes(early.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(value.get("error").is_some());
        assert_eq!(
            request(
                &bridge,
                headers.clone(),
                json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .await
            .status(),
            StatusCode::ACCEPTED
        );
        let message = json!({"jsonrpc":"2.0","id":3,"method":"tools/list"});
        let first = request(&bridge, headers.clone(), message.clone()).await;
        let value: Value = serde_json::from_slice(
            &axum::body::to_bytes(first.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(value["result"]["tools"][0]["name"], "owlery_command");
        let replay = request(&bridge, headers, message).await;
        let value: Value = serde_json::from_slice(
            &axum::body::to_bytes(replay.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("already used"));
        bridge.disable().await.unwrap();
    }
    #[tokio::test]
    async fn actual_listener_rejects_unauthenticated_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (_dir, bridge) = fixture();
        let started = bridge.enable().await.unwrap();
        let address = started
            .endpoint
            .trim_start_matches("http://")
            .trim_end_matches("/mcp");
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        socket.write_all(format!("POST /mcp HTTP/1.1\r\nHost: {address}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").as_bytes()).await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 401"));
        assert!(!response.contains(&started.token));
        bridge.disable().await.unwrap();
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;
    #[tokio::test]
    async fn queue_outcomes_are_recovered_and_missing_is_never_called_success() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Arc::new(Mutex::new(crate::queue::Queue::new()));
        let deps = crate::engine::Deps {
            queue: queue.clone(),
            path: dir.path().join("queue.json"),
            ssh_config: None,
            wake: Arc::default(),
            announce: Arc::default(),
            secrets: crate::secrets::Secrets::new(),
            journal: Arc::new(Mutex::new(crate::journal::Journal::open(
                dir.path().join("journal.json"),
            ))),
            snapshots: crate::snapshot::Store::new(dir.path().join("snapshots")),
            emitter: None,
        };
        let path = dir.path().join("audit.jsonl");
        let bridge = Bridge::new(Commands::new(deps.clone()), path.clone()).unwrap();
        let view = PendingView {
            id: "request".into(),
            session: "shared".into(),
            command: Command::Delete {
                profile: "profile".into(),
                path: "file".into(),
            },
            created: now(),
        };
        let id = queue.lock().await.enqueue_op(
            crate::queue::Op::Delete,
            "host".into(),
            PathBuf::new(),
            "/file".into(),
        );
        bridge
            .audit(&view, "completed", "queued", &[id])
            .await
            .unwrap();
        let restarted = Bridge::new(Commands::new(deps), path.clone()).unwrap();
        restarted
            .tracked
            .lock()
            .await
            .extend(read_tracked(&path).unwrap());
        restarted.record_finished().await;
        assert_eq!(
            restarted.tracked.lock().await.len(),
            1,
            "queued work is not complete"
        );
        queue
            .lock()
            .await
            .set_state(id, crate::queue::JobState::Done);
        restarted.record_finished().await;
        assert!(read_tracked(&path).unwrap().is_empty());
        let entries = restarted.audit_entries(1).await.unwrap();
        assert_eq!(entries[0].event, "transfer_finished");
        assert!(entries[0].message.contains("completed"));
        let other = PendingView {
            id: "removed".into(),
            ..view
        };
        restarted
            .audit(&other, "completed", "queued", &[999])
            .await
            .unwrap();
        restarted
            .tracked
            .lock()
            .await
            .extend(read_tracked(&path).unwrap());
        restarted.record_finished().await;
        let entries = restarted.audit_entries(1).await.unwrap();
        assert!(entries[0].message.contains("unknown"));
        assert!(!entries[0].message.contains(": completed"));
    }
}
