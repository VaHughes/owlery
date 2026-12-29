// SPDX-License-Identifier: GPL-3.0-or-later
//! Reviewed server-to-server copies. Source bytes are staged by the daemon,
//! then existing guarded queue uploads own commit, snapshots and retries.
use crate::{
    engine::Deps,
    queue::{Direction, JobState, Op},
    remote_access::Access,
    safe_component,
};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::Mutex;

const MAX_FILES: usize = 256;
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MAX_FILE: u64 = 64 * 1024 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub source_host: String,
    pub source_root: String,
    pub destination_host: String,
    pub destination_root: String,
    /// Safe relative paths, each a selected file or complete directory tree.
    pub paths: Vec<String>,
    pub replace: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Step {
    pub path: String,
    pub directory: bool,
    pub bytes: u64,
    pub expected: String,
    pub source_digest: String,
    pub job: Option<u64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub request: Request,
    pub steps: Vec<Step>,
    pub next: usize,
    pub status: String,
}
#[derive(Clone)]
pub struct Copies {
    deps: Deps,
    access: Access,
    root: PathBuf,
    plans: Arc<Mutex<Vec<Plan>>>,
    preparing: Arc<Mutex<()>>,
}
impl Copies {
    pub fn open(root: PathBuf, deps: Deps) -> Result<Self, String> {
        let plans: Vec<Plan> = match std::fs::read(root.join("plans.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("Unreadable remote copies: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.to_string()),
        };
        for plan in &plans {
            validate(&plan.request)?;
            if !plan.id.starts_with("copy-")
                || !safe_component(&plan.id)
                || plan.next > plan.steps.len()
                || plan
                    .steps
                    .iter()
                    .any(|s| !s.path.split('/').all(safe_component))
            {
                return Err(
                    "A saved remote copy is invalid; retain the state file for recovery.".into(),
                );
            }
        }
        let access = Access {
            ssh_config: deps.ssh_config.clone(),
            secrets: deps.secrets.clone(),
            emitter: deps.emitter.clone(),
        };
        Ok(Self {
            deps,
            access,
            root,
            plans: Arc::new(Mutex::new(plans)),
            preparing: Arc::new(Mutex::new(())),
        })
    }
    fn save(&self, plans: &[Plan]) -> Result<(), String> {
        use std::io::Write;
        std::fs::create_dir_all(&self.root).map_err(|e| e.to_string())?;
        let mut temp = tempfile::NamedTempFile::new_in(&self.root).map_err(|e| e.to_string())?;
        temp.write_all(&serde_json::to_vec(plans).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        temp.as_file().sync_all().map_err(|e| e.to_string())?;
        temp.persist(self.root.join("plans.json"))
            .map_err(|e| e.to_string())?;
        std::fs::File::open(&self.root)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn list(&self) -> Vec<Plan> {
        self.plans.lock().await.clone()
    }
    pub async fn prepare(&self, request: Request) -> Result<Plan, String> {
        validate(&request)?;
        let _preparing = self.preparing.lock().await;
        if self.plans.lock().await.len() >= 64 {
            return Err("Remove an old copy plan before adding another (64 plan limit).".into());
        }
        std::fs::create_dir_all(&self.root).map_err(|e| e.to_string())?;
        let stage = tempfile::Builder::new()
            .prefix("copy-")
            .tempdir_in(&self.root)
            .map_err(|e| e.to_string())?;
        let id = stage
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut source = self.access.open(&request.source_host).await?;
        let mut dest = self.access.open(&request.destination_host).await?;
        for (transport, root) in [
            (&mut source, &request.source_root),
            (&mut dest, &request.destination_root),
        ] {
            let canonical = transport.realpath(root).await.map_err(|e| e.to_string())?;
            if canonical.trim_end_matches('/') != root.trim_end_matches('/') {
                return Err("Copy roots must use their canonical server paths.".into());
            }
            transport.list_dir(root).await.map_err(|e| e.to_string())?;
        }
        let mut pending = request.paths.clone();
        pending.sort();
        pending.reverse();
        let mut steps = Vec::new();
        let mut total = 0u64;
        let mut seen = std::collections::HashSet::new();
        while let Some(rel) = pending.pop() {
            if !seen.insert(rel.clone()) {
                continue;
            }
            if steps.len() >= MAX_FILES {
                return Err(
                    "A server copy is limited to 256 files and directories; select a smaller tree."
                        .into(),
                );
            }
            let remote = join(&request.source_root, &rel);
            let (parent, leaf) = remote.rsplit_once('/').ok_or("Invalid source path")?;
            let entry = source
                .list_dir(if parent.is_empty() { "/" } else { parent })
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|e| e.name == leaf)
                .ok_or_else(|| format!("Source disappeared: {rel}"))?;
            if entry.is_link_or_special() {
                return Err(format!(
                    "Cannot safely copy a symlink or special file: {rel}"
                ));
            }
            if source.realpath(&remote).await.map_err(|e| e.to_string())? != remote {
                return Err(format!("Source crosses a symbolic link: {rel}"));
            }
            let target = join(&request.destination_root, &rel);
            let (dp, name) = target.rsplit_once('/').ok_or("Invalid destination")?;
            let parent_created = steps.iter().any(|s: &Step| {
                s.directory
                    && s.expected == crate::automation::EXPECT_ABSENT
                    && join(&request.destination_root, &s.path) == dp
            });
            let existing = if parent_created {
                None
            } else {
                dest.list_dir(if dp.is_empty() { "/" } else { dp })
                    .await
                    .map_err(|e| format!("Cannot inspect destination parent: {e}"))?
                    .into_iter()
                    .find(|e| e.name == name)
            };
            if entry.is_dir {
                let directory_expected = if existing.is_none() {
                    crate::automation::EXPECT_ABSENT
                } else {
                    "directory"
                };
                if let Some(e) = existing {
                    if !e.is_dir || e.is_link_or_special() {
                        return Err(format!("Destination is not a real directory: {rel}"));
                    }
                }
                let children = source.list_dir(&remote).await.map_err(|e| e.to_string())?;
                for child in children.into_iter().rev() {
                    if !safe_component(&child.name) {
                        return Err("Server returned an unsafe file name.".into());
                    }
                    pending.push(format!("{rel}/{}", child.name));
                }
                steps.push(Step {
                    path: rel,
                    directory: true,
                    bytes: 0,
                    expected: directory_expected.into(),
                    source_digest: String::new(),
                    job: None,
                });
            } else {
                if entry.len > MAX_FILE || total.saturating_add(entry.len) > MAX_BYTES {
                    return Err(
                        "Server copy staging is limited to 64 MiB per file and 512 MiB per plan."
                            .into(),
                    );
                }
                let expected = if let Some(e) = existing {
                    if e.is_dir || e.is_link_or_special() {
                        return Err(format!("Destination is not a regular file: {rel}"));
                    }
                    if !request.replace {
                        return Err(format!("Destination exists: {rel}. Enable replacement or choose another folder."));
                    }
                    let check = stage.path().join("destination-check");
                    fetch(&mut dest, &target, &check).await?;
                    let digest = crate::edit::digest_of(&check).ok_or("Cannot hash destination")?;
                    std::fs::remove_file(check).map_err(|e| e.to_string())?;
                    digest
                } else {
                    crate::automation::EXPECT_ABSENT.into()
                };
                let local = stage.path().join(steps.len().to_string());
                fetch(&mut source, &remote, &local).await?;
                // Queue retries may resume immediately after a machine crash;
                // the reviewed source must reach stable storage before its plan.
                std::fs::File::open(&local)
                    .and_then(|file| file.sync_all())
                    .map_err(|e| e.to_string())?;
                let bytes = std::fs::metadata(&local).map_err(|e| e.to_string())?.len();
                total = total.saturating_add(bytes);
                if total > MAX_BYTES {
                    return Err("Copy staging exceeds 512 MiB.".into());
                }
                let digest = crate::edit::digest_of(&local).ok_or("Cannot hash source copy")?;
                steps.push(Step {
                    path: rel,
                    directory: false,
                    bytes,
                    expected,
                    source_digest: digest,
                    job: None,
                });
            }
        }
        std::fs::File::open(stage.path())
            .and_then(|dir| dir.sync_all())
            .map_err(|e| e.to_string())?;
        let plan = Plan {
            id,
            request,
            steps,
            next: 0,
            status: "Awaiting review".into(),
        };
        let mut plans = self.plans.lock().await;
        if plans.len() >= 64 {
            return Err("Remote copy plan limit reached.".into());
        }
        plans.push(plan.clone());
        if let Err(e) = self.save(&plans) {
            plans.pop();
            return Err(e);
        }
        let _ = stage.keep();
        Ok(plan)
    }
    pub async fn execute(&self, id: &str) -> Result<(), String> {
        let mut plans = self.plans.lock().await;
        let plan = plans
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or("No such copy plan")?;
        if plan.status != "Awaiting review" {
            return Err("This plan has already been started.".into());
        }
        plan.status = "Copying".into();
        if let Err(error) = self.save(&plans) {
            plans.iter_mut().find(|p| p.id == id).unwrap().status = "Awaiting review".into();
            return Err(error);
        }
        Ok(())
    }
    pub async fn cancel(&self, id: &str) -> Result<(), String> {
        let mut plans = self.plans.lock().await;
        let index = plans
            .iter()
            .position(|p| p.id == id)
            .ok_or("No such copy plan")?;
        let previous = plans[index].status.clone();
        plans[index].status = "Cancelled".into();
        if let Err(e) = self.save(&plans) {
            plans[index].status = previous;
            return Err(e);
        }
        if let Some(step) = plans[index].steps.get(plans[index].next) {
            let mut queue = self.deps.queue.lock().await;
            let local = self.root.join(id).join(plans[index].next.to_string());
            let child = step
                .job
                .or_else(|| queue.jobs().find(|j| j.local == local).map(|j| j.id));
            if let Some(child) = child {
                queue.remove(child);
                queue.save(&self.deps.path).map_err(|e| e.to_string())?;
                self.deps.announce.notify_one();
            }
        }
        Ok(())
    }
    pub async fn remove(&self, id: &str) -> Result<(), String> {
        let mut plans = self.plans.lock().await;
        let index = plans
            .iter()
            .position(|p| p.id == id)
            .ok_or("No such copy plan")?;
        if plans[index].status == "Copying" {
            return Err("Cancel the copy before removing it.".into());
        }
        let removed = plans.remove(index);
        if let Err(error) = self.save(&plans) {
            plans.insert(index, removed);
            return Err(error);
        }
        // This directory is exclusively daemon-created; user paths never enter it.
        if id.starts_with("copy-") && safe_component(id) {
            let _ = std::fs::remove_dir_all(self.root.join(id));
        }
        Ok(())
    }
    pub async fn run(self) {
        // What was last written, so an idle loop writes nothing. Saving on
        // every pass synced `plans.json` and its folder once a second for the
        // life of the daemon, with no plans at all (2026-12-09).
        let mut written: Option<Vec<u8>> = None;
        loop {
            let mut plans = self.plans.lock().await;
            // A cancelled plan wins over a queue checkpoint left by a crash.
            for plan in plans.iter().filter(|p| p.status == "Cancelled") {
                let local = self.root.join(&plan.id).join(plan.next.to_string());
                let mut queue = self.deps.queue.lock().await;
                let child = queue.jobs().find(|j| j.local == local).map(|j| j.id);
                if let Some(id) = child {
                    queue.remove(id);
                    if let Err(e) = queue.save(&self.deps.path) {
                        tracing::error!("could not persist cancelled copy: {e}");
                    }
                }
            }
            for plan in plans.iter_mut().filter(|p| p.status == "Copying") {
                if let Err(e) = self.tick(plan).await {
                    plan.status = format!("Stopped: {e}");
                }
            }
            let now = serde_json::to_vec(&*plans).ok();
            if now.is_none() || now != written {
                match self.save(&plans) {
                    Ok(()) => written = now,
                    Err(e) => tracing::error!("could not persist remote copies: {e}"),
                }
            }
            drop(plans);
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
    async fn tick(&self, plan: &mut Plan) -> Result<(), String> {
        if plan.next >= plan.steps.len() {
            plan.status = "Complete".into();
            return Ok(());
        }
        let step = &mut plan.steps[plan.next];
        // Existing folders are structure, not newly created objects to undo.
        if step.directory && step.expected == "directory" {
            plan.next += 1;
            return Ok(());
        }

        let local = self.root.join(&plan.id).join(plan.next.to_string());
        let queue = self.deps.queue.lock().await;
        // Recover a crash between the queue checkpoint and the plan checkpoint.
        if step.job.is_none() {
            step.job = queue.jobs().find(|j| j.local == local).map(|j| j.id);
        }
        if let Some(id) = step.job {
            let job = queue
                .get(id)
                .ok_or("The child queue job was removed; its outcome is unknown.")?;
            match &job.state {
                JobState::Done => plan.next += 1,
                JobState::Failed { reason } if !job.will_be_retried() => return Err(reason.clone()),
                _ => (),
            }
            return Ok(());
        }
        // Up to 64 MiB of hashing. The queue must keep answering meanwhile,
        // and nothing else can start this step: `run` holds the plans.
        drop(queue);
        if !step.directory
            && crate::limit::blocking(|| crate::edit::digest_of(&local)).as_deref()
                != Some(&step.source_digest)
        {
            return Err("Staged source changed or is missing; prepare a fresh copy.".into());
        }
        let mut queue = self.deps.queue.lock().await;
        let op = if step.directory {
            Op::MakeDir
        } else {
            Op::Transfer {
                direction: Direction::Upload,
                and_remove_source: false,
                only_if_unchanged: Some(step.expected.clone()),
            }
        };
        let id = queue.enqueue_op(
            op,
            plan.request.destination_host.clone(),
            local,
            join(&plan.request.destination_root, &step.path),
        );
        if let Err(e) = queue.save(&self.deps.path) {
            queue.remove(id);
            return Err(e.to_string());
        }
        step.job = Some(id);
        self.deps.wake.notify_one();
        self.deps.announce.notify_one();
        Ok(())
    }
}
fn join(root: &str, rel: &str) -> String {
    format!("{}/{rel}", root.trim_end_matches('/'))
}
pub fn validate(r: &Request) -> Result<(), String> {
    crate::commands::validate_host(&r.source_host)?;
    crate::commands::validate_host(&r.destination_host)?;
    if r.source_host.is_empty() || r.destination_host.is_empty() {
        return Err("Choose both servers.".into());
    }
    if !r.source_root.starts_with('/') || !r.destination_root.starts_with('/') {
        return Err("Server roots must be absolute.".into());
    }
    if r.source_host == r.destination_host && r.source_root == r.destination_root {
        return Err("Source and destination are the same folder.".into());
    }
    if r.paths.is_empty()
        || r.paths.len() > MAX_FILES
        || r.paths.iter().any(|p| !p.split('/').all(safe_component))
    {
        return Err("Select safe relative source paths.".into());
    }
    Ok(())
}
async fn fetch(
    t: &mut Box<dyn owlery_transport::Transport>,
    remote: &str,
    local: &std::path::Path,
) -> Result<(), String> {
    let mut exceeded = false;
    let mut progress = |n| {
        if n > MAX_FILE {
            exceeded = true;
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(120),
        t.download(remote, local, &mut progress),
    )
    .await
    .map_err(|_| "Server read timed out")?
    .map_err(|e| e.to_string())?;
    if exceeded {
        return Err("A server-copy file exceeds 64 MiB.".into());
    }
    Ok(())
}
pub struct RemoteCopyService(pub Copies);
#[zbus::interface(name = "io.owlery.RemoteCopy1")]
impl RemoteCopyService {
    async fn prepare(&self, request: &str) -> zbus::fdo::Result<String> {
        let request = serde_json::from_str(request)
            .map_err(|e| zbus::fdo::Error::InvalidArgs(format!("{e}")))?;
        let plan = self
            .0
            .prepare(request)
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        serde_json::to_string(&plan).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }
    async fn execute(&self, id: &str) -> zbus::fdo::Result<()> {
        self.0.execute(id).await.map_err(zbus::fdo::Error::Failed)
    }
    async fn list(&self) -> zbus::fdo::Result<String> {
        serde_json::to_string(&self.0.list().await)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }
    async fn cancel(&self, id: &str) -> zbus::fdo::Result<()> {
        self.0.cancel(id).await.map_err(zbus::fdo::Error::Failed)
    }
    async fn remove(&self, id: &str) -> zbus::fdo::Result<()> {
        self.0.remove(id).await.map_err(zbus::fdo::Error::Failed)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn live_copy_stages_exact_bytes_copies_trees_and_refuses_late_destinations() {
        let Some(rig) = owlery_testkit::rig::find() else {
            return;
        };
        let uploads = rig.sandbox.parent().unwrap().join("uploads");
        std::fs::create_dir_all(&uploads).unwrap();
        let remote = tempfile::Builder::new()
            .prefix("remote-copy-test-")
            .tempdir_in(uploads)
            .unwrap();
        let from = remote.path().join("source");
        let to = remote.path().join("target");
        std::fs::create_dir_all(from.join("tree")).unwrap();
        std::fs::create_dir(&to).unwrap();
        std::fs::write(from.join("tree/file"), b"reviewed bytes").unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut copies = copies(state.path());
        copies.deps.ssh_config = Some(rig.dir.join("ssh_config"));
        copies.access.ssh_config = copies.deps.ssh_config.clone();
        let request = Request {
            source_host: "spike-direct".into(),
            source_root: from.to_string_lossy().into(),
            destination_host: "spike-direct".into(),
            destination_root: to.to_string_lossy().into(),
            paths: vec!["tree".into()],
            replace: false,
        };
        let plan = copies.prepare(request.clone()).await.unwrap();
        assert!(!to.join("tree").exists());
        std::fs::write(from.join("tree/file"), b"changed after review").unwrap();
        copies.execute(&plan.id).await.unwrap();
        let engine = tokio::spawn(crate::engine::Engine::new(copies.deps.clone()).run());
        let worker = tokio::spawn(copies.clone().run());
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let plans = copies.list().await;
                if plans[0].status == "Complete" {
                    break;
                }
                assert!(
                    !plans[0].status.starts_with("Stopped"),
                    "{}",
                    plans[0].status
                );
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(to.join("tree/file")).unwrap(),
            b"reviewed bytes"
        );
        assert_eq!(
            std::fs::read(from.join("tree/file")).unwrap(),
            b"changed after review"
        );
        worker.abort();
        std::fs::write(from.join("late"), b"source").unwrap();
        let mut request = request;
        request.paths = vec!["late".into()];
        let plan = copies.prepare(request).await.unwrap();
        std::fs::write(to.join("late"), b"arrived during review").unwrap();
        copies.execute(&plan.id).await.unwrap();
        let worker = tokio::spawn(copies.clone().run());
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let plan = copies
                    .list()
                    .await
                    .into_iter()
                    .find(|p| p.id == plan.id)
                    .unwrap();
                if plan.status.starts_with("Stopped") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(to.join("late")).unwrap(),
            b"arrived during review"
        );
        worker.abort();
        engine.abort();
    }
    #[tokio::test]
    async fn live_reviewed_parent_cannot_redirect_files_or_directory_creation() {
        let Some(rig) = owlery_testkit::rig::find() else {
            return;
        };
        let uploads = rig.sandbox.parent().unwrap().join("uploads");
        std::fs::create_dir_all(&uploads).unwrap();
        for directory in [false, true] {
            let remote = tempfile::Builder::new()
                .prefix("remote-copy-link-test-")
                .tempdir_in(&uploads)
                .unwrap();
            let from = remote.path().join("source");
            let to = remote.path().join("target");
            let outside = remote.path().join("outside");
            for path in [from.join("tree"), to.join("tree"), outside.clone()] {
                std::fs::create_dir_all(path).unwrap();
            }
            if directory {
                std::fs::create_dir(from.join("tree/new")).unwrap();
            } else {
                std::fs::write(from.join("tree/new"), b"must not redirect").unwrap();
            }
            let state = tempfile::tempdir().unwrap();
            let mut copies = copies(state.path());
            copies.deps.ssh_config = Some(rig.dir.join("ssh_config"));
            copies.access.ssh_config = copies.deps.ssh_config.clone();
            let plan = copies
                .prepare(Request {
                    source_host: "spike-direct".into(),
                    source_root: from.to_string_lossy().into(),
                    destination_host: "spike-direct".into(),
                    destination_root: to.to_string_lossy().into(),
                    paths: vec!["tree".into()],
                    replace: false,
                })
                .await
                .unwrap();
            std::fs::rename(to.join("tree"), to.join("old-tree")).unwrap();
            std::os::unix::fs::symlink(&outside, to.join("tree")).unwrap();
            copies.execute(&plan.id).await.unwrap();
            let engine = tokio::spawn(crate::engine::Engine::new(copies.deps.clone()).run());
            let worker = tokio::spawn(copies.clone().run());
            tokio::time::timeout(std::time::Duration::from_secs(20), async {
                loop {
                    if copies.deps.queue.lock().await.jobs().any(
                        |j| matches!(&j.state,JobState::Failed{reason}if (reason.contains("parent") || reason.contains("canonical path"))),
                    ) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
            assert!(!outside.join("new").exists());
            worker.abort();
            engine.abort();
        }
    }
    fn copies(root: &std::path::Path) -> Copies {
        let deps = Deps {
            queue: Arc::new(Mutex::new(crate::queue::Queue::new())),
            path: root.join("queue.json"),
            ssh_config: None,
            wake: Arc::new(tokio::sync::Notify::new()),
            announce: Arc::new(tokio::sync::Notify::new()),
            secrets: crate::secrets::Secrets::in_memory_only(),
            journal: Arc::new(Mutex::new(crate::journal::Journal::open(
                root.join("journal.json"),
            ))),
            snapshots: crate::snapshot::Store::new(root.join("snapshots")),
            emitter: None,
        };
        Copies::open(root.join("copies"), deps).unwrap()
    }
    fn staged(copies: &Copies) -> Plan {
        let id = "copy-test".to_owned();
        let local = copies.root.join(&id).join("0");
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::write(&local, b"source").unwrap();
        Plan {
            id,
            request: Request {
                source_host: "source".into(),
                source_root: "/from".into(),
                destination_host: "target".into(),
                destination_root: "/to".into(),
                paths: vec!["file".into()],
                replace: false,
            },
            steps: vec![Step {
                path: "file".into(),
                directory: false,
                bytes: 6,
                expected: crate::automation::EXPECT_ABSENT.into(),
                source_digest: crate::edit::digest_of(&local).unwrap(),
                job: None,
            }],
            next: 0,
            status: "Copying".into(),
        }
    }
    #[tokio::test]
    async fn failed_checkpoint_preserves_review_and_saved_staging() {
        let root = tempfile::tempdir().unwrap();
        let copies = copies(root.path());
        let mut plan = staged(&copies);
        plan.status = "Awaiting review".into();
        copies.plans.lock().await.push(plan.clone());
        copies.save(&copies.list().await).unwrap();
        // A directory at the checkpoint path makes atomic replacement fail,
        // including when tests run with privileges that bypass file modes.
        std::fs::remove_file(copies.root.join("plans.json")).unwrap();
        std::fs::create_dir(copies.root.join("plans.json")).unwrap();
        assert!(copies.execute(&plan.id).await.is_err());
        assert_eq!(copies.list().await[0].status, "Awaiting review");
        assert!(copies.remove(&plan.id).await.is_err());
        assert_eq!(copies.list().await[0].id, plan.id);
        assert_eq!(
            std::fs::read(copies.root.join(&plan.id).join("0")).unwrap(),
            b"source"
        );
        std::fs::remove_dir(copies.root.join("plans.json")).unwrap();
        copies.execute(&plan.id).await.unwrap();
        assert_eq!(copies.list().await[0].status, "Copying");
    }
    #[tokio::test]
    async fn restart_recovers_child_without_duplicate_and_preserves_guard() {
        let root = tempfile::tempdir().unwrap();
        let copies = copies(root.path());
        let mut plan = staged(&copies);
        copies.save(&[plan.clone()]).unwrap();
        copies.tick(&mut plan).await.unwrap();
        let restarted = Copies::open(copies.root.clone(), copies.deps.clone()).unwrap();
        let mut old_plan = restarted.list().await.remove(0);
        restarted.tick(&mut old_plan).await.unwrap();
        assert_eq!(copies.deps.queue.lock().await.len(), 1);
        let id = old_plan.steps[0].job.unwrap();
        let mut queue = copies.deps.queue.lock().await;
        assert!(
            matches!(&queue.get(id).unwrap().op,Op::Transfer {only_if_unchanged:Some(expected),..} if expected==crate::automation::EXPECT_ABSENT)
        );
        queue.give_up(id, "destination changed".into());
        drop(queue);
        assert_eq!(
            restarted.tick(&mut old_plan).await.unwrap_err(),
            "destination changed"
        );
    }
    #[tokio::test]
    async fn modified_staging_and_unknown_outcomes_never_enqueue_another_copy() {
        let root = tempfile::tempdir().unwrap();
        let copies = copies(root.path());
        let mut plan = staged(&copies);
        std::fs::write(copies.root.join(&plan.id).join("0"), b"different").unwrap();
        assert!(copies
            .tick(&mut plan)
            .await
            .unwrap_err()
            .contains("Staged source"));
        assert!(copies.deps.queue.lock().await.is_empty());
        let mut plan = staged(&copies);
        copies.tick(&mut plan).await.unwrap();
        copies
            .deps
            .queue
            .lock()
            .await
            .remove(plan.steps[0].job.unwrap());
        assert!(copies
            .tick(&mut plan)
            .await
            .unwrap_err()
            .contains("unknown"));
        assert!(copies.deps.queue.lock().await.is_empty());
    }
    #[tokio::test]
    async fn cancellation_persists_and_removes_only_its_child() {
        let root = tempfile::tempdir().unwrap();
        let copies = copies(root.path());
        let mut plan = staged(&copies);
        copies.tick(&mut plan).await.unwrap();
        copies.plans.lock().await.push(plan.clone());
        copies.cancel(&plan.id).await.unwrap();
        assert!(copies.deps.queue.lock().await.is_empty());
        assert_eq!(
            Copies::open(copies.root.clone(), copies.deps.clone())
                .unwrap()
                .list()
                .await[0]
                .status,
            "Cancelled"
        );
    }
    #[test]
    fn refuses_unsafe_paths_and_same_endpoints() {
        let mut r = Request {
            source_host: "a".into(),
            destination_host: "b".into(),
            source_root: "/x".into(),
            destination_root: "/y".into(),
            paths: vec!["a/../b".into()],
            replace: false,
        };
        assert!(validate(&r).is_err());
        r.paths = vec!["a/b".into()];
        assert!(validate(&r).is_ok());
        r.destination_host = r.source_host.clone();
        r.destination_root = r.source_root.clone();
        assert!(validate(&r).is_err());
    }
}
