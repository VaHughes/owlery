// SPDX-License-Identifier: GPL-3.0-or-later

//! Talking to the transfer daemon.
//!
//! The window never moves a file itself. It asks `io.owlery.Daemon` to, and
//! watches. That is the whole reason the daemon exists —
//! "closing the window never kills an upload" — and it only holds if the window
//! is genuinely a client rather than a process that also happens to transfer.
//!
//! Two threads of control, as everywhere else in this crate: zbus runs on the
//! tokio runtime, GTK owns the main thread, and updates cross on a channel that
//! a `glib` local future drains. The proxy itself never touches the GTK thread.

use owlery_daemon::queue::Direction;

use owlery_daemon::service::JobView;

use crate::queue_view::JobAction;
use tokio::runtime::Handle;

/// Client-side view of `io.owlery.Queue1`.
///
/// Typed rather than dynamic `call()`, so a signature drift fails loudly at
/// deserialize time instead of quietly returning nothing. The strings are
/// literals because attribute macros cannot read consts; they mirror
/// `owlery_daemon::{BUS_NAME, OBJECT_PATH}`, and the test below holds them to it.
#[zbus::proxy(
    interface = "io.owlery.Queue1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Queue {
    fn enqueue(&self, direction: &str, host: &str, local: &str, remote: &str) -> zbus::Result<u64>;
    fn enqueue_move(
        &self,
        direction: &str,
        host: &str,
        local: &str,
        remote: &str,
    ) -> zbus::Result<u64>;
    fn enqueue_remove_dir(&self, side: &str, host: &str, path: &str) -> zbus::Result<u64>;
    fn list(&self) -> zbus::Result<Vec<JobView>>;
    fn cancel(&self, id: u64) -> zbus::Result<()>;
    fn cancel_all(&self) -> zbus::Result<u32>;
    fn clear_finished(&self) -> zbus::Result<u32>;
    fn pause(&self, id: u64) -> zbus::Result<()>;
    fn resume(&self, id: u64) -> zbus::Result<()>;
    fn retry(&self, id: u64) -> zbus::Result<()>;

    #[zbus(signal)]
    fn queue_changed(&self) -> zbus::Result<()>;
}

/// Only a collision the user agreed to replace can use an unconditional
/// transfer. In particular, Keep Both chooses another *free* name.
#[derive(Clone, Copy)]
pub enum Intent {
    Copy,
    Move,
}

fn request(direction: Direction, replace: bool) -> &'static str {
    match (direction, replace) {
        (Direction::Upload, true) => "upload",
        (Direction::Download, true) => "download",
        (Direction::Upload, false) => "upload-new",
        (Direction::Download, false) => "download-new",
    }
}

/// A connected daemon, callable from the GTK thread.
#[derive(Clone)]
pub struct QueueClient {
    rt: Handle,
    proxy: QueueProxy<'static>,
}

/// Latest snapshot of the queue.
pub type Updates = crate::bus::Listings<JobView>;
pub type Command = tokio::sync::oneshot::Receiver<Result<(), String>>;

impl QueueClient {
    /// Connect, take a first listing, and start watching.
    ///
    /// The returned channel carries a full listing per change rather than a
    /// delta. A queue is small and the daemon's own signal is deliberately
    /// coarse, so re-reading is cheaper than reconciling — and a client that
    /// rebuilds from scratch cannot drift out of step with the daemon, which a
    /// client applying deltas eventually does.
    pub fn connect(
        rt: Handle,
    ) -> tokio::sync::oneshot::Receiver<Result<(QueueClient, Updates), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = rt.clone();
        rt.spawn(async move {
            let _ = tx.send(Self::establish(handle).await);
        });
        rx
    }

    async fn establish(rt: Handle) -> Result<(QueueClient, Updates), String> {
        let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
        let proxy = QueueProxy::new(&conn).await.map_err(crate::bus::describe)?;

        // Subscribed *before* the first listing, not after. A change landing
        // between the two would otherwise be missed entirely, and the panel
        // would sit on a stale queue until something else happened to move it.
        let stream = proxy
            .receive_queue_changed()
            .await
            .map_err(crate::bus::describe)?;

        // Called before anything is rendered, so a daemon that is not there is
        // reported once, here, rather than at the first transfer — a panel that
        // draws happily and then cannot enqueue has misled the user about
        // whether their file is going anywhere.
        let first = proxy.list().await.map_err(crate::bus::describe)?;

        let watcher = proxy.clone();
        let rx = crate::bus::watch_list(first, stream, move || {
            let watcher = watcher.clone();
            async move { watcher.list().await }
        });

        Ok((QueueClient { rt, proxy }, rx))
    }

    /// The daemon owns both halves of a move, even if the window closes.
    pub fn transfer(
        &self,
        host: &str,
        direction: Direction,
        src: &str,
        dst: &str,
        intent: Intent,
        replace: bool,
    ) -> tokio::sync::oneshot::Receiver<Result<u64, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let proxy = self.proxy.clone();
        let (local, remote) = match direction {
            Direction::Upload => (src.to_owned(), dst.to_owned()),
            Direction::Download => (dst.to_owned(), src.to_owned()),
        };
        let host = host.to_owned();
        let request = request(direction, replace);
        self.rt.spawn(async move {
            let r = match intent {
                Intent::Copy => proxy.enqueue(request, &host, &local, &remote).await,
                Intent::Move => proxy.enqueue_move(request, &host, &local, &remote).await,
            };
            let _ = tx.send(r.map_err(crate::bus::describe));
        });
        rx
    }

    /// Queue the removal of an empty directory, to run after the jobs ahead of it.
    ///
    /// The ordering is the point: a move's source folders can only go once
    /// their contents have, and "after" is what a queue is for.
    pub fn remove_dir_after(
        &self,
        side: &str,
        host: &str,
        path: &str,
    ) -> tokio::sync::oneshot::Receiver<Result<u64, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let proxy = self.proxy.clone();
        let (side, host, path) = (side.to_owned(), host.to_owned(), path.to_owned());
        self.rt.spawn(async move {
            let r = proxy
                .enqueue_remove_dir(&side, &host, &path)
                .await
                .map_err(crate::bus::describe);
            let _ = tx.send(r);
        });
        rx
    }

    /// The next listing confirms success. A refused action may not change
    /// the queue at all, so the caller must also see its error.
    fn command(
        &self,
        call: impl std::future::Future<Output = zbus::Result<()>> + Send + 'static,
    ) -> Command {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.rt.spawn(async move {
            let _ = tx.send(call.await.map_err(crate::bus::describe));
        });
        rx
    }

    pub fn clear_finished(&self) -> Command {
        let proxy = self.proxy.clone();
        self.command(async move { proxy.clear_finished().await.map(|_| ()) })
    }

    pub fn act(&self, id: u64, action: JobAction) -> Command {
        let proxy = self.proxy.clone();
        self.command(async move {
            match action {
                JobAction::Pause => proxy.pause(id).await,
                JobAction::Resume => proxy.resume(id).await,
                JobAction::Retry => proxy.retry(id).await,
                JobAction::Cancel => proxy.cancel(id).await,
            }
        })
    }

    /// One call. A loop would race the engine starting another job.
    pub fn cancel_all(&self) -> Command {
        let proxy = self.proxy.clone();
        self.command(async move { proxy.cancel_all().await.map(|_| ()) })
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_proxy_addresses_the_daemon_the_daemon_publishes() {
        // The proxy attribute takes literals because macros cannot read consts,
        // so nothing but this test stops the two drifting apart — and the
        // symptom of drift is a window that silently finds no daemon.
        assert_eq!(owlery_daemon::BUS_NAME, "io.owlery.Daemon");
        assert_eq!(owlery_daemon::OBJECT_PATH, "/io/owlery/Daemon");
    }
}
