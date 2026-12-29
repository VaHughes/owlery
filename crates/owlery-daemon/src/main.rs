// SPDX-License-Identifier: GPL-3.0-or-later

//! Owlery's transfer daemon.
//!
//! The requirement: "closing the window never kills an upload; reboot mid-transfer,
//! queue resumes." That property is only true if something outside the window owns
//! the work, which is what this is.
//!
//! It owns the queue, persists it crash-safely, serves it on D-Bus, and runs the
//! engine that actually moves the bytes. The lifecycle and the durability landed
//! first on purpose — they are the parts that are painful to retrofit — and the
//! engine hangs off them.

use anyhow::Context;
use owlery_daemon::engine::Engine;
use owlery_daemon::journal::{journal_path, Journal};
use owlery_daemon::queue::Queue;
use owlery_daemon::secrets::Secrets;
use owlery_daemon::service::{
    queue_path, EditService, FilesService, HistoryService, QueueService, SecretService,
};
use owlery_daemon::snapshot::Store;
use owlery_daemon::{BUS_NAME, OBJECT_PATH};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing_subscriber::EnvFilter;
use zbus::fdo;

fn main() -> anyhow::Result<()> {
    if let Some(flag) = std::env::args_os().nth(1) {
        match flag.to_str() {
            Some("--version" | "-V") => println!("owlery-daemon {}", owlery_daemon::RELEASE),
            Some("--help" | "-h") => println!(
                "usage: owlery-daemon [--version]\n\n\
                 Run Owlery's transfer service on the session bus.\n\
                 A native installation starts it automatically on first use."
            ),
            _ => anyhow::bail!("unknown argument — try `owlery-daemon --help`"),
        }
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_env("OWLERY_LOG").unwrap_or_else(|_| "info".into()))
        .with_target(false)
        .init();

    // Everything that changes this process's environment happens here, before
    // the runtime starts its worker threads. `setenv` while another thread
    // reads the environment (every `Command::spawn` does) is undefined
    // behavior in glibc, and it is why `set_var` is `unsafe` from Rust 2024
    // (2026-12-09).
    //
    // Say which agent, if any, before anything tries to authenticate. The
    // failure this prevents is invisible otherwise: no agent means
    // "Permission denied (publickey)" or a passphrase prompt for a key the user
    // loaded once on purpose, and nothing on screen mentions an agent at all.
    match owlery_transport::agent::adopt() {
        owlery_transport::agent::Found::FromEnvironment(sock) => {
            tracing::info!(socket = %sock.display(), "using the ssh agent from the environment");
        }
        owlery_transport::agent::Found::Adopted(sock) => {
            tracing::info!(
                socket = %sock.display(),
                "SSH_AUTH_SOCK was not set; adopted the agent socket found in XDG_RUNTIME_DIR"
            );
        }
        owlery_transport::agent::Found::None => {
            // Not a warning. Most people authenticate with a key file and never
            // run an agent, and crying about it every start is how a log stops
            // being read.
            tracing::info!(
                "no ssh agent found — key files still work. If you use an agent and \
                 started this as a systemd unit, its environment needs SSH_AUTH_SOCK \
                 (systemctl --user import-environment SSH_AUTH_SOCK)"
            );
        }
    }

    // Point ssh at our askpass helper before anything connects. Without it a
    // password-authenticated host cannot be reached at all; with a missing
    // helper nothing is lost but that path, so it is logged rather than fatal.
    if owlery_transport::askpass::install_default() {
        tracing::info!("password prompts will be answered through owlery-askpass");
    } else {
        tracing::warn!(
            "owlery-askpass was not found beside this binary — key and agent \
             authentication still work, password-authenticated hosts will not"
        );
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?
        .block_on(run())
}

async fn run() -> anyhow::Result<()> {
    // No core dumps. This process holds cached passwords and, while the vault
    // is open, the key to every stored one; a crash on a machine running
    // systemd-coredump wrote them all where `coredumpctl` reads them back
    // (2026-12-09). A limit rather than `PR_SET_DUMPABLE`, which would also
    // hand `/proc/self` to root and so change the uid `ssh_config::me` reads.
    // Inherited by the ssh processes, which hold the same secrets.
    let none = rustix::process::Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    if let Err(e) = rustix::process::setrlimit(rustix::process::Resource::Core, none) {
        tracing::warn!("could not turn off core dumps: {e}");
    }

    let path = queue_path()?;
    let queue =
        Queue::load(&path).with_context(|| format!("loading the queue from {}", path.display()))?;

    tracing::info!(
        queue = %path.display(),
        jobs = queue.len(),
        pending = queue.pending(),
        "owlery-daemon starting"
    );
    if queue.pending() > 0 {
        // Worth saying out loud: this is the promise the daemon exists to keep.
        tracing::info!("{} job(s) survived the last shutdown", queue.pending());
    }

    let queue = Arc::new(Mutex::new(queue));
    // Shared so the service can nudge the engine the moment work arrives, rather
    // than the engine discovering it on its next poll.
    let wake = Arc::new(tokio::sync::Notify::new());
    // The other direction: both writers poke this after persisting, and the task
    // below turns it into a `QueueChanged` signal. Kept out of the queue's two
    // writers so neither of them has to know a bus exists.
    let announce = Arc::new(tokio::sync::Notify::new());
    let secrets = Secrets::new();

    // The safety rails. Pruned after the bus name is claimed (a second daemon
    // that loses the claim must not prune) and then hourly (`prune_kept`): a
    // daemon that runs for weeks would otherwise never trim a store that has
    // a ceiling. A copy a transfer is still taking is never pruned (`Store`'s
    // `taken`).
    let journal = Arc::new(Mutex::new(Journal::open(journal_path()?)));
    let snapshots = Store::default_store()?;
    // Working copies from edit sessions. The directory is made now rather than
    // on the first Begin: `ReadWritePaths=` in the unit permits a directory, it
    // does not create one, and a path that is not there is a fatal
    // 226/NAMESPACE rather than a feature that quietly does not work.
    let edit_root = owlery_daemon::edit::edit_dir()?;
    std::fs::create_dir_all(&edit_root)
        .with_context(|| format!("making {}", edit_root.display()))?;
    owlery_daemon::edit::report_orphans(&edit_root);
    // `resuming`, not `new`: ids name directories on disk, and the working
    // copies left in them are never deleted on the way out. Counting from 1
    // again would hand the next Ctrl+E an id whose directory already holds
    // somebody's unsent work, and the first thing a new session does is
    // download over it.
    let edits = Arc::new(Mutex::new(owlery_daemon::edit::Edits::resuming(&edit_root)));
    let edits_announce = Arc::new(tokio::sync::Notify::new());

    let service = QueueService::new(
        Arc::clone(&queue),
        path.clone(),
        Arc::clone(&wake),
        Arc::clone(&announce),
    );

    // Point ssh at a specific config when asked. Unset means ssh reads the user's
    // own ~/.ssh/config, which is the whole point of arm A — tests set it to the
    // rig so they never touch a developer's real SSH world.
    let ssh_config = std::env::var_os("OWLERY_SSH_CONFIG").map(std::path::PathBuf::from);
    if let Some(cfg) = &ssh_config {
        tracing::info!(config = %cfg.display(), "using an explicit ssh config");
    }

    // Serve the interface before claiming the name, so no method call can arrive at a
    // connection that has nothing published on it yet.
    let conn = zbus::connection::Builder::session()
        .serve_at(OBJECT_PATH, service)
        .serve_at(
            OBJECT_PATH,
            SecretService::new(secrets.clone()).with_queue(Arc::clone(&queue)),
        )
        .serve_at(
            OBJECT_PATH,
            FilesService::new(
                Arc::clone(&journal),
                snapshots.clone(),
                Arc::clone(&queue),
                path.clone(),
                Arc::clone(&wake),
                Arc::clone(&announce),
            ),
        )
        .serve_at(
            OBJECT_PATH,
            EditService::new(
                Arc::clone(&edits),
                edit_root,
                Arc::clone(&queue),
                path.clone(),
                Arc::clone(&wake),
                Arc::clone(&announce),
                Arc::clone(&edits_announce),
            ),
        )
        .build()
        .await
        .context("starting the D-Bus service")?;

    let background_deps = owlery_daemon::engine::Deps {
        queue: Arc::clone(&queue),
        path: path.clone(),
        ssh_config: ssh_config.clone(),
        wake: Arc::clone(&wake),
        announce: Arc::clone(&announce),
        secrets: secrets.clone(),
        journal: Arc::clone(&journal),
        snapshots: snapshots.clone(),
        emitter: Some(
            zbus::object_server::SignalEmitter::new(&conn, OBJECT_PATH)
                .context("an emitter for background questions")?,
        ),
    };
    let remote_access = owlery_daemon::remote_access::Access {
        ssh_config: ssh_config.clone(),
        secrets: secrets.clone(),
        emitter: background_deps.emitter.clone(),
    };
    conn.object_server()
        .at(
            OBJECT_PATH,
            HistoryService::new(
                Arc::clone(&journal),
                snapshots.clone(),
                Arc::clone(&queue),
                path.clone(),
                Arc::clone(&wake),
                Arc::clone(&announce),
            )
            .with_access(remote_access.clone()),
        )
        .await
        .context("publishing history")?;
    let commands = owlery_daemon::commands::Commands::new(background_deps.clone());
    conn.object_server()
        .at(
            OBJECT_PATH,
            owlery_daemon::commands::CommandService(commands.clone()),
        )
        .await
        .context("publishing command planning")?;
    let bridge = owlery_daemon::bridge::Bridge::new(
        commands.clone(),
        path.with_file_name("agent-audit.jsonl"),
    )
    .map_err(anyhow::Error::msg)?;
    conn.object_server()
        .at(
            OBJECT_PATH,
            owlery_daemon::bridge::BridgeService(bridge.clone()),
        )
        .await
        .context("publishing agent bridge management")?;
    let copies = owlery_daemon::remote_copy::Copies::open(
        path.with_file_name("remote-copies"),
        background_deps.clone(),
    )
    .map_err(anyhow::Error::msg)?;
    conn.object_server()
        .at(
            OBJECT_PATH,
            owlery_daemon::remote_copy::RemoteCopyService(copies.clone()),
        )
        .await
        .context("publishing server-to-server copies")?;
    let automation = owlery_daemon::automation::Automation::open(
        path.with_file_name("automations.json"),
        background_deps,
    )
    .map_err(anyhow::Error::msg)?;
    conn.object_server()
        .at(
            OBJECT_PATH,
            owlery_daemon::automation_service::AutomationService::new(automation.clone()),
        )
        .await
        .context("publishing saved sync automations")?;

    // Single instance, enforced rather than assumed.
    //
    // Refuse a second owner explicitly. A daemon waiting its turn would
    // still be alive and writing the same queue file as the first one.
    let reply = conn
        .request_name_with_flags(BUS_NAME, fdo::RequestNameFlags::DO_NOT_QUEUE)
        .await
        .with_context(|| {
            format!(
                "could not claim {BUS_NAME} — another owlery-daemon is almost certainly \
                 already running. Two would write the same queue file."
            )
        })?;
    if reply != fdo::RequestNameReply::PrimaryOwner {
        anyhow::bail!(
            "another owlery-daemon already owns {BUS_NAME} — refusing to start a second \
             one, because both would write the same queue file"
        );
    }

    // Only now, as the one daemon: a second one started by hand or by an
    // activation race used to prune the live daemon's kept versions and resume
    // records before discovering it could not start (2026-12-09). Still before
    // the engine and every background task start, which is the race the
    // comment above is about.
    {
        let jobs = queue.lock().await;
        journal.lock().await.recover_requests(&jobs);
    }
    prune_kept(&journal, &queue, &snapshots).await;
    tracing::info!(
        kept_bytes = snapshots.size(),
        "keeping previous versions of replaced files"
    );
    // And hourly after that, so a daemon that is never restarted is bounded
    // too (`Store::prune` says why this cannot race a transfer).
    {
        let (journal, queue, snapshots) =
            (Arc::clone(&journal), Arc::clone(&queue), snapshots.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60 * 60)).await;
                prune_kept(&journal, &queue, &snapshots).await;
            }
        });
    }
    // Resume records nobody came back for (`owlery_transport::resume`). Each is
    // a few hundred bytes, but one is left by every transfer that never finished.
    owlery_transport::resume::Ledger::default_dir()
        .prune()
        .await;

    // Emit QueueChanged for whoever is listening. Declared on the interface from
    // the start and, until now, never actually sent — a client that subscribed
    // heard nothing and had no way to tell that from a quiet queue.
    let iface = conn
        .object_server()
        .interface::<_, QueueService>(OBJECT_PATH)
        .await
        .context("looking up the published queue interface")?;
    let announcer = Arc::clone(&announce);
    tokio::spawn(async move {
        loop {
            announcer.notified().await;
            if let Err(e) = QueueService::queue_changed(iface.signal_emitter()).await {
                // Not fatal: a bus that will not carry a signal is a reason for
                // clients to fall behind, not for transfers to stop.
                tracing::warn!("could not emit QueueChanged: {e}");
            }
        }
    });

    // The same shape as the queue's announcer above, and separate from it on
    // purpose: a client watching what it is editing must not have to filter a
    // signal that fires on every byte-count checkpoint.
    let edits_iface = conn
        .object_server()
        .interface::<_, EditService>(OBJECT_PATH)
        .await
        .context("looking up the published edit interface")?;
    let edits_announcer = Arc::clone(&edits_announce);
    tokio::spawn(async move {
        loop {
            edits_announcer.notified().await;
            if let Err(e) = EditService::edits_changed(edits_iface.signal_emitter()).await {
                tracing::warn!("could not emit EditsChanged: {e}");
            }
        }
    });

    tokio::spawn(bridge.run());
    tokio::spawn(automation.run());
    tokio::spawn(copies.run());
    tokio::spawn(owlery_daemon::edit::run_remote(
        owlery_daemon::edit::RemoteDeps {
            edits: Arc::clone(&edits),
            announce: Arc::clone(&edits_announce),
            access: remote_access,
            interval: owlery_daemon::edit::REMOTE_INTERVAL,
            timeout: owlery_daemon::edit::REMOTE_TIMEOUT,
        },
    ));

    tokio::spawn(owlery_daemon::edit::run(owlery_daemon::edit::Deps {
        edits,
        queue: Arc::clone(&queue),
        queue_path: path.clone(),
        wake: Arc::clone(&wake),
        queue_announce: Arc::clone(&announce),
        announce: edits_announce,
    }));

    tokio::spawn(
        Engine::new(owlery_daemon::engine::Deps {
            queue: Arc::clone(&queue),
            path: path.clone(),
            ssh_config,
            wake: Arc::clone(&wake),
            announce: Arc::clone(&announce),
            secrets: secrets.clone(),
            journal: Arc::clone(&journal),
            snapshots: snapshots.clone(),
            emitter: Some(
                zbus::object_server::SignalEmitter::new(&conn, OBJECT_PATH)
                    .context("an emitter for the engine's own questions")?,
            ),
        })
        .run(),
    );

    tracing::info!("listening on {BUS_NAME} at {OBJECT_PATH}");

    tokio::select! {
        () = shutdown_signal() => {}
        () = conn.closed() => {
            // A window can leave without affecting transfers. Losing the
            // session bus itself also loses our exclusive bus name. Stop
            // before another service can work the same persisted queue,
            // without a final write from this now unowned copy.
            tracing::info!("session bus closed, stopping Owlery");
            return Ok(());
        }
    }

    // Save on the way out. Every mutation already persisted, so this is belt and
    // braces rather than the mechanism — but a clean exit should never be the thing
    // that loses work.
    let queue = queue.lock().await;
    queue
        .save(&path)
        .with_context(|| format!("saving the queue to {}", path.display()))?;
    tracing::info!(pending = queue.pending(), "owlery-daemon stopped");
    Ok(())
}

/// Remove kept versions nothing refers to, the stale and, over the store's
/// ceiling, the oldest.
async fn prune_kept(
    journal: &Mutex<Journal>,
    queue: &Mutex<owlery_daemon::queue::Queue>,
    snapshots: &Store,
) {
    // `None` when the journal could not be read cleanly, and then only age
    // decides: a torn line may be the only mention of a kept version.
    // Read the queue first. A finishing job moves its reference into
    // History before clearing the queue, so this order cannot miss both.
    let queued = queue
        .lock()
        .await
        .kept_earlier()
        .map(str::to_owned)
        .collect();
    let referenced = journal.lock().await.referenced_snapshots();
    if referenced.is_none() {
        tracing::warn!(
            "the journal has a line that could not be read, so kept versions \
             are pruned by age only this time"
        );
    }
    let snapshots = snapshots.clone();
    let removed =
        tokio::task::spawn_blocking(move || snapshots.prune(referenced.as_ref(), &queued))
            .await
            .unwrap_or(0);
    if removed > 0 {
        tracing::info!(removed, "pruned kept versions");
    }
}

/// Wait for the ways a user service is actually asked to stop: Ctrl-C when run by
/// hand, SIGTERM when systemd stops it.
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("could not listen for SIGTERM: {e}");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("interrupted"),
        _ = term.recv() => tracing::info!("terminated"),
    }
}
