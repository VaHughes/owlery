// SPDX-License-Identifier: GPL-3.0-or-later
//! Reviewed, bounded command plans shared by the CLI and Agent Bridge.
//! Profiles are resolved once and retained with a single-use, expiring plan.
use crate::{
    engine::Deps,
    profiles::{Bookmark, Bookmarks},
    queue::{Direction, Op},
    remote_access::Access,
    sync_plan::{self, Found},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const MAX_ENTRIES: usize = 20_000;
const MAX_DIGEST: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    List {
        profile: String,
        #[serde(default)]
        path: String,
    },
    Copy {
        profile: String,
        local: String,
        remote: String,
        direction: Direction,
    },
    Move {
        profile: String,
        local: String,
        remote: String,
        direction: Direction,
    },
    Delete {
        profile: String,
        path: String,
    },
    Sync {
        profile: String,
        direction: Direction,
        #[serde(default)]
        excludes: Vec<String>,
        #[serde(default)]
        mirror: bool,
    },
}
impl Command {
    pub fn profile(&self) -> &str {
        match self {
            Self::List { profile, .. }
            | Self::Copy { profile, .. }
            | Self::Move { profile, .. }
            | Self::Delete { profile, .. }
            | Self::Sync { profile, .. } => profile,
        }
    }
    pub fn mutates(&self) -> bool {
        matches!(
            self,
            Self::Copy { .. } | Self::Move { .. } | Self::Delete { .. }
        )
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preview {
    pub id: String,
    pub command: Command,
    pub description: String,
    pub replaces: bool,
    pub irreversible: bool,
    pub rows: Vec<serde_json::Value>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultView {
    pub message: String,
    pub jobs: Vec<u64>,
    pub rows: Vec<serde_json::Value>,
}
struct Plan {
    preview: Preview,
    profile: Bookmark,
    operation: Option<(Op, PathBuf, String)>,
    delete_guard: Option<String>,
    created: Instant,
}
#[derive(Clone)]
pub struct Commands {
    deps: Deps,
    plans: Arc<Mutex<HashMap<String, Plan>>>,
}
impl Commands {
    pub fn new(deps: Deps) -> Self {
        Self {
            deps,
            plans: Arc::default(),
        }
    }
    pub async fn job_views(&self, ids: &[u64]) -> Vec<Option<crate::service::JobView>> {
        let queue = self.deps.queue.lock().await;
        ids.iter()
            .map(|id| queue.get(*id).map(crate::service::JobView::from))
            .collect()
    }
    pub fn profiles(&self) -> Result<Vec<Bookmark>, String> {
        let path = Bookmarks::path().ok_or("cannot locate saved profiles")?;
        let (profiles, error) = Bookmarks::load(&path);
        if let Some(error) = error {
            return Err(error);
        }
        Ok(profiles
            .items()
            .iter()
            .filter(|row| row.address().is_some())
            .map(|row| row.place().clone())
            .collect())
    }
    pub fn profile(&self, name: &str) -> Result<Bookmark, String> {
        let matches: Vec<_> = self
            .profiles()?
            .into_iter()
            .filter(|p| p.name == name)
            .collect();
        if matches.len() != 1 {
            return Err(format!(
                "expected one saved profile named {name:?}; found {}",
                matches.len()
            ));
        }
        let mut profile = matches[0].clone();
        profile.host = owlery_transport::Target {
            host: profile.host,
            config_file: None,
        }
        .canonical_host()
        .map_err(|e| e.to_string())?;
        Ok(profile)
    }
    fn access(&self) -> Access {
        Access {
            ssh_config: self.deps.ssh_config.clone(),
            secrets: self.deps.secrets.clone(),
            emitter: self.deps.emitter.clone(),
        }
    }
    pub async fn prepare(&self, command: Command) -> Result<Preview, String> {
        let profile = self.profile(command.profile())?;
        self.prepare_for(command, profile).await
    }
    pub async fn prepare_for(
        &self,
        command: Command,
        profile: Bookmark,
    ) -> Result<Preview, String> {
        if command.profile() != profile.name {
            return Err("command names a different profile".into());
        }
        validate_host(&profile.host)?;
        let root = Path::new(&profile.local);
        if !root.is_absolute() || std::fs::canonicalize(root).map_err(|e| e.to_string())? != root {
            return Err("saved local root must be absolute and canonical".into());
        }
        absolute_remote(&profile.remote)?;
        let mut remote = self.access().open(&profile.host).await?;
        if remote
            .realpath(&profile.remote)
            .await
            .map_err(|e| e.to_string())?
            != profile.remote
        {
            return Err("saved remote root must be canonical; it changed or is a symlink".into());
        }
        let mut preview = Preview {
            id: nonce()?,
            command: command.clone(),
            description: String::new(),
            replaces: false,
            irreversible: false,
            rows: Vec::new(),
        };
        let mut delete_guard = None;
        let operation = match &command {
            Command::List { path, .. } => {
                let path = remote_child(&profile.remote, path)?;
                check_remote(remote.as_mut(), &profile.remote, &path, true).await?;
                let entries = remote.list_dir(&path).await.map_err(|e| e.to_string())?;
                if entries.len() > MAX_ENTRIES {
                    return Err("listing exceeds 20,000 entries".into());
                }
                preview.rows = entries.into_iter().map(|e|serde_json::json!({"name":e.name,"directory":e.is_dir,"bytes":e.len,"modified":e.modified})).collect();
                preview.description = format!("List {}:{}", profile.host, path);
                None
            }
            Command::Copy {
                local,
                remote: path,
                direction,
                ..
            }
            | Command::Move {
                local,
                remote: path,
                direction,
                ..
            } => {
                let moving = matches!(command, Command::Move { .. });
                let local = local_child(root, local)?;
                let path = remote_child(&profile.remote, path)?;
                check_remote(remote.as_mut(), &profile.remote, &path, false).await?;
                let entry = remote_entry(remote.as_mut(), &path).await?;
                let local_entry = match std::fs::symlink_metadata(&local) {
                    Ok(m) => Some(m),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e.to_string()),
                };
                if local_entry.as_ref().is_some_and(|m| !m.is_file())
                    || entry
                        .as_ref()
                        .is_some_and(|e| e.is_dir || e.is_link_or_special())
                {
                    return Err(
                        "copy/move requires regular files; use sync --dry-run to review trees"
                            .into(),
                    );
                }
                let expected = match direction {
                    Direction::Upload => {
                        if local_entry.is_none() {
                            return Err("local source is missing".into());
                        }
                        if let Some(e) = entry {
                            if e.len > owlery_settings::Settings::current().keep_replaced_bytes() {
                                return Err(
                                    "destination exceeds the configured snapshot limit".into()
                                );
                            }
                            preview.replaces = true;
                            remote_digest(remote.as_mut(), &path, e.len).await?
                        } else {
                            crate::automation::EXPECT_ABSENT.into()
                        }
                    }
                    Direction::Download => {
                        if entry.is_none() {
                            return Err("remote source is missing".into());
                        }
                        if let Some(m) = local_entry {
                            preview.replaces = true;
                            if m.len()
                                > MAX_DIGEST
                                    .min(owlery_settings::Settings::current().keep_replaced_bytes())
                            {
                                return Err("destination exceeds 64 MiB review limit".into());
                            }
                            crate::edit::digest_of(&local)
                                .ok_or("could not digest local destination")?
                        } else {
                            crate::automation::EXPECT_ABSENT.into()
                        }
                    }
                };
                preview.description = format!(
                    "{} {direction:?}: {} ↔ {}:{}{}",
                    if moving { "Move" } else { "Copy" },
                    local.display(),
                    profile.host,
                    path,
                    if preview.replaces {
                        " (replace; previous version kept)"
                    } else {
                        " (new destination)"
                    }
                );
                Some((
                    Op::Transfer {
                        direction: *direction,
                        and_remove_source: moving,
                        only_if_unchanged: Some(expected),
                    },
                    local,
                    path,
                ))
            }
            Command::Delete { path, .. } => {
                let path = remote_child(&profile.remote, path)?;
                if path == profile.remote {
                    return Err("cannot delete the session root".into());
                }
                check_remote(remote.as_mut(), &profile.remote, &path, false).await?;
                let entry = remote_entry(remote.as_mut(), &path)
                    .await?
                    .ok_or("remote file does not exist")?;
                if entry.is_dir {
                    return Err(
                        "rm removes a single file; recursive deletion is not supported".into(),
                    );
                }
                if entry.len
                    > owlery_settings::Settings::current()
                        .keep_replaced_bytes()
                        .min(MAX_DIGEST)
                {
                    return Err("file exceeds snapshot limit; command deletion refuses an irreversible loss".into());
                }
                delete_guard = Some(remote_digest(remote.as_mut(), &path, entry.len).await?);
                preview.description =
                    format!("Delete {}:{} (previous version kept)", profile.host, path);
                Some((Op::Delete, PathBuf::new(), path))
            }
            Command::Sync {
                direction,
                excludes,
                mirror,
                ..
            } => {
                // Blocking: up to twenty thousand `lstat`s, and the patterns
                // can come from an agent. Off the async threads, which every
                // transfer's progress shares.
                let local = {
                    let (root, excludes) = (root.to_path_buf(), excludes.clone());
                    tokio::task::spawn_blocking(move || local_walk(&root, &excludes))
                        .await
                        .map_err(|e| e.to_string())??
                };
                let server = remote_walk(remote.as_mut(), &profile.remote, excludes).await?;
                let (way, source, destination) = match direction {
                    Direction::Upload => (sync_plan::Way::ToRemote, &local, &server),
                    Direction::Download => (sync_plan::Way::ToLocal, &server, &local),
                };
                let plan = sync_plan::plan(
                    way,
                    if *mirror {
                        sync_plan::Mode::Mirror
                    } else {
                        sync_plan::Mode::Additive
                    },
                    source,
                    destination,
                    excludes,
                );
                preview.description = format!("Dry run: {}", plan.summary());
                preview.rows=plan.steps.iter().map(|s|serde_json::json!({"path":s.rel,"action":format!("{:?}",s.act),"selected":s.ticked,"reason":format!("{:?}",s.why)})).chain(plan.held.iter().map(|h|serde_json::json!({"path":h.rel,"held":format!("{:?}",h.why)}))).collect();
                None
            }
        };
        let mut plans = self.plans.lock().await;
        plans.retain(|_, p| p.created.elapsed() < Duration::from_secs(300));
        if plans.len() >= 64 {
            return Err("too many pending command plans".into());
        }
        plans.insert(
            preview.id.clone(),
            Plan {
                preview: preview.clone(),
                profile,
                operation,
                delete_guard,
                created: Instant::now(),
            },
        );
        Ok(preview)
    }
    pub async fn execute(&self, id: &str, approve_replace: bool) -> Result<ResultView, String> {
        let plan = self
            .plans
            .lock()
            .await
            .remove(id)
            .ok_or("plan expired or was already used")?;
        if plan.created.elapsed() > Duration::from_secs(300) {
            return Err("plan expired; review again".into());
        }
        if plan.preview.replaces && !approve_replace {
            return Err("replacement was not approved".into());
        }
        let mut jobs = Vec::new();
        if let Some((op, local, remote)) = plan.operation {
            // Revalidate roots and symlinks at execution, using the reviewed profile
            // rather than a possibly edited bookmarks file.
            let root = Path::new(&plan.profile.local);
            if std::fs::canonicalize(root).map_err(|e| e.to_string())? != root {
                return Err("local root changed since review".into());
            }
            if !local.as_os_str().is_empty() {
                local_child(root, &local.to_string_lossy())?;
            }
            let mut connection = self.access().open(&plan.profile.host).await?;
            if connection
                .realpath(&plan.profile.remote)
                .await
                .map_err(|e| e.to_string())?
                != plan.profile.remote
            {
                return Err("remote root changed since review".into());
            }
            check_remote(connection.as_mut(), &plan.profile.remote, &remote, false).await?;
            let mut queue = self.deps.queue.lock().await;
            let id = queue.enqueue_op(op, plan.profile.host.clone(), local, remote);
            if let Some(digest) = plan.delete_guard {
                queue.set_delete_guard(id, digest);
            }
            if let Err(error) = queue.save(&self.deps.path) {
                queue.remove(id);
                return Err(format!("could not persist command: {error}"));
            }
            self.deps.announce.notify_one();
            self.deps.wake.notify_waiters();
            jobs.push(id);
        }
        Ok(ResultView {
            message: plan.preview.description,
            jobs,
            rows: plan.preview.rows,
        })
    }
}

/// Headless review has no plaintext credential-warning screen. Inspect the
/// parsed identity rather than a case-sensitive string prefix, so whitespace,
/// mixed-case schemes and loopback-only S3 HTTP cannot bypass this policy.
pub fn validate_host(host: &str) -> Result<(), String> {
    use owlery_transport::{Destination, Target};
    let target = Target {
        host: host.into(),
        config_file: None,
    };
    let encrypted = match target.destination().map_err(|e| e.to_string())? {
        Destination::Ssh(_) => true,
        Destination::Ftp(address) => address.encrypted,
        Destination::S3(address) => address.endpoint.starts_with("https://"),
        Destination::WebDav(address) => address.endpoint.starts_with("https://"),
    };
    if encrypted {
        Ok(())
    } else {
        Err(
            "plaintext profiles are refused by reviewed commands; use an encrypted saved profile"
                .into(),
        )
    }
}

pub fn nonce() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| e.to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
fn absolute_remote(path: &str) -> Result<(), String> {
    if !path.starts_with('/')
        || path.contains('\0')
        || path.split('/').any(|p| p == ".." || p == ".")
    {
        Err("remote root must be an absolute canonical path".into())
    } else {
        Ok(())
    }
}
pub fn relative(path: &str) -> Result<(), String> {
    if path.contains('\0')
        || path.contains('\\')
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        Err("path must be relative, without . or .. components".into())
    } else {
        Ok(())
    }
}
fn remote_child(root: &str, rel: &str) -> Result<String, String> {
    relative(rel)?;
    Ok(if rel.is_empty() {
        root.to_owned()
    } else {
        format!("{}/{rel}", root.trim_end_matches('/'))
    })
}
fn local_child(root: &Path, path: &str) -> Result<PathBuf, String> {
    let path = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        relative(path)?;
        root.join(path)
    };
    let rel = path
        .strip_prefix(root)
        .map_err(|_| "local path lies outside the saved profile root")?;
    relative(&rel.to_string_lossy())?;
    let mut check = root.to_path_buf();
    for part in rel.components() {
        check.push(part);
        match std::fs::symlink_metadata(&check) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err("symlinks are not allowed in command paths".into())
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && check == path => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(path)
}
async fn check_remote(
    t: &mut dyn owlery_transport::Transport,
    root: &str,
    path: &str,
    directory: bool,
) -> Result<(), String> {
    let parent = if directory {
        path
    } else {
        path.rsplit_once('/')
            .map(|(p, _)| if p.is_empty() { "/" } else { p })
            .ok_or("invalid remote path")?
    };
    let canonical = t.realpath(parent).await.map_err(|e| e.to_string())?;
    if canonical != parent
        || !(canonical == root
            || canonical.starts_with(&format!("{}/", root.trim_end_matches('/'))))
    {
        return Err("remote path escaped its session root or traverses a symlink".into());
    }
    if !directory
        && remote_entry(t, path)
            .await?
            .as_ref()
            .is_some_and(|e| e.is_link_or_special())
    {
        return Err("remote symlinks are not allowed".into());
    }
    Ok(())
}
async fn remote_entry(
    t: &mut dyn owlery_transport::Transport,
    path: &str,
) -> Result<Option<owlery_transport::Entry>, String> {
    let (parent, leaf) = path.rsplit_once('/').ok_or("invalid path")?;
    Ok(t.list_dir(if parent.is_empty() { "/" } else { parent })
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|e| e.name == leaf))
}
pub(crate) async fn remote_digest(
    t: &mut dyn owlery_transport::Transport,
    path: &str,
    size: u64,
) -> Result<String, String> {
    if size > MAX_DIGEST {
        return Err("destination exceeds 64 MiB review limit".into());
    }
    crate::transfer_check::digest_remote(
        t,
        path,
        size,
        &mut |_| std::ops::ControlFlow::Continue(()),
    )
    .await
    .map(|(digest, _)| digest)
    .map_err(|e| owlery_transport::plain(&e))
}
fn local_walk(root: &Path, excludes: &[String]) -> Result<Vec<Found>, String> {
    let mut out = Vec::new();
    let mut pending = vec![String::new()];
    while let Some(dir) = pending.pop() {
        for item in std::fs::read_dir(root.join(&dir)).map_err(|e| e.to_string())? {
            let item = item.map_err(|e| e.to_string())?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF-8 filename")?;
            let rel = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            if excludes.iter().any(|p| sync_plan::excluded(&rel, p)) {
                continue;
            }
            let metadata = item.path().symlink_metadata().map_err(|e| e.to_string())?;
            if !metadata.is_file() && !metadata.is_dir() {
                return Err(format!("cannot safely walk {rel}: symlink or special file"));
            }
            let is_dir = metadata.is_dir();
            if is_dir {
                pending.push(rel.clone());
            }
            out.push(Found {
                rel,
                is_dir,
                len: metadata.len(),
                modified: metadata
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64),
            });
            if out.len() > MAX_ENTRIES {
                return Err("tree exceeds 20,000 entries".into());
            }
        }
    }
    Ok(out)
}
async fn remote_walk(
    t: &mut dyn owlery_transport::Transport,
    root: &str,
    excludes: &[String],
) -> Result<Vec<Found>, String> {
    let mut out = Vec::new();
    let mut pending = vec![String::new()];
    while let Some(dir) = pending.pop() {
        let path = remote_child(root, &dir)?;
        check_remote(t, root, &path, true).await?;
        for e in t.list_dir(&path).await.map_err(|e| e.to_string())? {
            relative(&e.name)?;
            if e.name.is_empty() || e.name.contains('/') {
                return Err("invalid server filename".into());
            }
            let special = e.is_link_or_special();
            let rel = if dir.is_empty() {
                e.name
            } else {
                format!("{dir}/{}", e.name)
            };
            if excludes.iter().any(|p| sync_plan::excluded(&rel, p)) {
                continue;
            }
            if special {
                return Err(format!("cannot safely walk symlink {rel}"));
            }
            if e.is_dir {
                pending.push(rel.clone());
            }
            out.push(Found {
                rel,
                is_dir: e.is_dir,
                len: e.len,
                modified: e.modified,
            });
            if out.len() > MAX_ENTRIES {
                return Err("tree exceeds 20,000 entries".into());
            }
        }
    }
    Ok(out)
}

pub struct CommandService(pub Commands);
#[zbus::interface(name = "io.owlery.Commands1")]
impl CommandService {
    async fn profiles(&self) -> zbus::fdo::Result<String> {
        encode(self.0.profiles().map_err(zbus::fdo::Error::Failed)?)
    }
    async fn prepare(&self, json: &str) -> zbus::fdo::Result<String> {
        let command =
            serde_json::from_str(json).map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))?;
        encode(
            self.0
                .prepare(command)
                .await
                .map_err(zbus::fdo::Error::Failed)?,
        )
    }
    async fn execute(&self, id: &str, approve_replace: bool) -> zbus::fdo::Result<String> {
        encode(
            self.0
                .execute(id, approve_replace)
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
    fn parsed_transport_identity_enforces_plaintext_policy() {
        for host in [
            "ftp://u@example.com",
            "  FTP://u@example.com  ",
            "WeBdAv://u@example.com/files",
            "s3+http://key@127.0.0.1/bucket",
        ] {
            assert!(validate_host(host).is_err(), "{host}");
        }
        for host in [
            "alias",
            "ftps://u@example.com",
            "webdavs://u@example.com/files",
            "s3://key@s3.example.com/bucket",
        ] {
            assert!(validate_host(host).is_ok(), "{host}");
        }
    }

    #[test]
    fn paths_cannot_escape() {
        for p in ["../secret", "/etc/passwd", "a/../../b", "a\\b", "a\0b"] {
            assert!(relative(p).is_err(), "{p:?}");
        }
        assert!(relative("a/b").is_ok());
        assert!(relative("").is_ok());
    }
    #[test]
    fn local_symlink_and_prefix_sibling_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("escape")).unwrap();
        assert!(local_child(&root, "escape/secret").is_err());
        assert!(local_child(&root, &format!("{}-sibling/file", root.display())).is_err());
        assert!(local_child(&root, "new-file").is_ok());
    }
    #[test]
    fn malformed_commands_cannot_smuggle_flags() {
        assert!(serde_json::from_str::<Command>(
            r#"{"op":"list","profile":"p","path":"","approved":true}"#
        )
        .is_err());
    }
    #[test]
    fn excluded_symlink_does_not_break_walk() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/", dir.path().join("excluded")).unwrap();
        assert!(local_walk(dir.path(), &[]).is_err());
        assert!(local_walk(dir.path(), &["excluded".into()])
            .unwrap()
            .is_empty());
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    async fn terminal(queue: &Arc<Mutex<crate::queue::Queue>>, id: u64) -> crate::queue::JobState {
        for _ in 0..300 {
            let state = queue.lock().await.get(id).unwrap().state.clone();
            if matches!(
                state,
                crate::queue::JobState::Done | crate::queue::JobState::Failed { .. }
            ) {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("command job did not finish");
    }
    #[tokio::test]
    async fn reviewed_commands_list_sync_copy_move_and_guard_deletion_on_live_sftp() {
        let Some(rig) = owlery_testkit::rig::find() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let uploads = rig.dir.join("sandbox/uploads");
        std::fs::create_dir_all(&uploads).unwrap();
        let remote = tempfile::tempdir_in(&uploads).unwrap();
        let local = dir.path().join("local");
        std::fs::create_dir(&local).unwrap();
        let config = rig
            .ssh_config_via(owlery_testkit::rig::RIG_PORT, dir.path())
            .unwrap();
        let deps = Deps {
            queue: Arc::new(Mutex::new(crate::queue::Queue::new())),
            path: dir.path().join("queue.json"),
            ssh_config: Some(config),
            wake: Arc::default(),
            announce: Arc::default(),
            secrets: crate::secrets::Secrets::new(),
            journal: Arc::new(Mutex::new(crate::journal::Journal::open(
                dir.path().join("journal.json"),
            ))),
            snapshots: crate::snapshot::Store::new(dir.path().join("snapshots")),
            emitter: None,
        };
        let commands = Commands::new(deps.clone());
        let profile = Bookmark {
            name: "test".into(),
            host: "rig".into(),
            local: local.to_string_lossy().into_owned(),
            remote: remote.path().to_string_lossy().into_owned(),
        };
        std::fs::write(local.join("source"), "local source bytes").unwrap();
        std::fs::write(remote.path().join("server"), "server bytes").unwrap();
        let list = commands
            .prepare_for(
                Command::List {
                    profile: "test".into(),
                    path: String::new(),
                },
                profile.clone(),
            )
            .await
            .unwrap();
        assert!(list.rows.iter().any(|r| r["name"] == "server"));
        let result = commands.execute(&list.id, false).await.unwrap();
        assert!(result.jobs.is_empty());
        assert!(commands.execute(&list.id, false).await.is_err());
        let sync = commands
            .prepare_for(
                Command::Sync {
                    profile: "test".into(),
                    direction: Direction::Upload,
                    excludes: Vec::new(),
                    mirror: true,
                },
                profile.clone(),
            )
            .await
            .unwrap();
        assert!(sync.rows.iter().any(|r| r["path"] == "source"));
        assert!(commands
            .execute(&sync.id, false)
            .await
            .unwrap()
            .jobs
            .is_empty());
        assert_eq!(deps.queue.lock().await.len(), 0);
        let copy = commands
            .prepare_for(
                Command::Copy {
                    profile: "test".into(),
                    local: "source".into(),
                    remote: "uploaded".into(),
                    direction: Direction::Upload,
                },
                profile.clone(),
            )
            .await
            .unwrap();
        let id = commands.execute(&copy.id, false).await.unwrap().jobs[0];
        assert!(commands.execute(&copy.id, false).await.is_err());
        let engine = tokio::spawn(crate::engine::Engine::new(deps.clone()).run());
        assert!(matches!(
            terminal(&deps.queue, id).await,
            crate::queue::JobState::Done
        ));
        assert_eq!(
            std::fs::read(remote.path().join("uploaded")).unwrap(),
            b"local source bytes"
        );
        let download = commands
            .prepare_for(
                Command::Move {
                    profile: "test".into(),
                    local: "downloaded".into(),
                    remote: "server".into(),
                    direction: Direction::Download,
                },
                profile.clone(),
            )
            .await
            .unwrap();
        let id = commands.execute(&download.id, false).await.unwrap().jobs[0];
        assert!(matches!(
            terminal(&deps.queue, id).await,
            crate::queue::JobState::Done
        ));
        assert!(!remote.path().join("server").exists());
        assert_eq!(
            std::fs::read(local.join("downloaded")).unwrap(),
            b"server bytes"
        );
        let delete = commands
            .prepare_for(
                Command::Delete {
                    profile: "test".into(),
                    path: "uploaded".into(),
                },
                profile.clone(),
            )
            .await
            .unwrap();
        std::fs::write(remote.path().join("uploaded"), "late server changes").unwrap();
        let id = commands.execute(&delete.id, false).await.unwrap().jobs[0];
        assert!(matches!(
            terminal(&deps.queue, id).await,
            crate::queue::JobState::Failed { .. }
        ));
        assert_eq!(
            std::fs::read(remote.path().join("uploaded")).unwrap(),
            b"late server changes"
        );
        // A new review approves the actual bytes, and the guarded delete keeps
        // a journalled snapshot which history can restore.
        let delete = commands
            .prepare_for(
                Command::Delete {
                    profile: "test".into(),
                    path: "uploaded".into(),
                },
                profile.clone(),
            )
            .await
            .unwrap();
        let id = commands.execute(&delete.id, false).await.unwrap().jobs[0];
        assert!(matches!(
            terminal(&deps.queue, id).await,
            crate::queue::JobState::Done
        ));
        assert!(!remote.path().join("uploaded").exists());
        let outside = commands
            .prepare_for(
                Command::List {
                    profile: "test".into(),
                    path: "../".into(),
                },
                profile,
            )
            .await;
        assert!(outside.is_err());
        engine.abort();
    }
}
