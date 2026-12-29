// SPDX-License-Identifier: GPL-3.0-or-later

//! Reading the daemon's journal, and asking it to put something back.
//!
//! A separate client from [`crate::queue`] for the same reason the daemon
//! serves a separate interface: what happened is a different question from what
//! is happening, and the two lists answer to different buttons.

use owlery_daemon::service::OperationView;
use tokio::runtime::Handle;

#[zbus::proxy(
    interface = "io.owlery.History1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait History {
    fn recent_operations(&self, limit: u32) -> zbus::Result<Vec<OperationView>>;
    fn undo(&self, id: u64) -> zbus::Result<u64>;
    fn kept_bytes(&self) -> zbus::Result<u64>;
}

/// How much history to show. Enough to find this morning's mistake, few enough
/// that the list is scanned rather than searched.
pub const SHOWN: u32 = 40;

#[derive(Clone)]
pub struct HistoryClient {
    rt: Handle,
    proxy: HistoryProxy<'static>,
}

impl HistoryClient {
    /// Connect to the daemon's history interface.
    pub fn connect(rt: Handle) -> tokio::sync::oneshot::Receiver<Option<HistoryClient>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = rt.clone();
        rt.spawn(async move {
            let client = async {
                let conn = crate::bus::session().await.ok()?;
                let proxy = HistoryProxy::new(&conn).await.ok()?;
                Some(HistoryClient { rt: handle, proxy })
            }
            .await;
            let _ = tx.send(client);
        });
        rx
    }

    /// The most recent operations, newest first.
    pub fn recent(&self) -> tokio::sync::oneshot::Receiver<Result<Vec<OperationView>, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let proxy = self.proxy.clone();
        self.rt.spawn(async move {
            let _ = tx.send(
                proxy
                    .recent_operations(SHOWN)
                    .await
                    .map_err(crate::bus::describe),
            );
        });
        rx
    }

    /// Put back what operation `id` replaced.
    ///
    /// The reply says what happened rather than a bare id, because the two
    /// outcomes are different to a person: a local file is back *now*, while a
    /// remote one has been queued and will take as long as it takes.
    pub fn undo(&self, id: u64) -> tokio::sync::oneshot::Receiver<Result<String, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let proxy = self.proxy.clone();
        self.rt.spawn(async move {
            let reply = match proxy.undo(id).await {
                Ok(0) => Ok("Put back.".to_owned()),
                Ok(job) => Ok(format!("Queued the restore as job {job}.")),
                Err(e) => Err(crate::bus::describe(e)),
            };
            let _ = tx.send(reply);
        });
        rx
    }

    /// How much disk the kept versions are using.
    pub fn kept_bytes(&self) -> tokio::sync::oneshot::Receiver<u64> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let proxy = self.proxy.clone();
        self.rt.spawn(async move {
            let _ = tx.send(proxy.kept_bytes().await.unwrap_or(0));
        });
        rx
    }
}
