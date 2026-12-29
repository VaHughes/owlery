// SPDX-License-Identifier: GPL-3.0-or-later

//! Asking the daemon to delete, rename, or make a folder.
//!
//! The window does none of it itself, for the same reason it moves no bytes:
//! the daemon owns the journal and the kept copies, so an operation performed
//! here would be one the history could not show and the user could not put
//! back. A local delete needs no connection and no queue, but it still needs to
//! be *recorded*, and the record lives in one place.
//!
//! Every call answers with a queue job id, or `0` when it was already done —
//! remote work is queued because that is where the daemon's ssh sessions are,
//! local work finishes inline. Callers do not branch on which: a zero means
//! "look at the pane", a job id means "watch the queue", and both are true
//! whatever the daemon decided.

use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::browser::Side;

/// Client-side view of `io.owlery.Files1`.
///
/// Typed rather than a dynamic `call()`, so a signature drift fails loudly at
/// deserialize time instead of quietly returning nothing.
#[zbus::proxy(
    interface = "io.owlery.Files1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Files {
    fn delete(&self, side: &str, host: &str, path: &str) -> zbus::Result<u64>;
    fn remove_dir(&self, side: &str, host: &str, path: &str) -> zbus::Result<u64>;
    fn rename(&self, side: &str, host: &str, from: &str, to: &str) -> zbus::Result<u64>;
    fn make_dir(&self, side: &str, host: &str, path: &str) -> zbus::Result<u64>;
}

/// A connected daemon, callable from the GTK thread.
#[derive(Clone)]
pub struct FilesClient {
    rt: Handle,
    proxy: FilesProxy<'static>,
}

/// The word the daemon expects for a side.
///
/// Here rather than at each call site: four call sites each writing `"remote"`
/// is four chances to write `"Remote"` and get a refusal that reads like a bug
/// in the daemon.
const fn wire(side: Side) -> &'static str {
    match side {
        Side::Local => "local",
        Side::Remote => "remote",
    }
}

impl FilesClient {
    /// Connect. Fails when there is no daemon, which the caller reports once
    /// rather than at the first delete.
    pub fn connect(rt: Handle) -> oneshot::Receiver<Result<FilesClient, String>> {
        let (tx, rx) = oneshot::channel();
        let handle = rt.clone();
        rt.spawn(async move {
            let r = async {
                let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
                let proxy = FilesProxy::new(&conn).await.map_err(crate::bus::describe)?;
                Ok(FilesClient { rt: handle, proxy })
            }
            .await;
            let _ = tx.send(r);
        });
        rx
    }

    /// Delete one file.
    pub fn delete(
        &self,
        side: Side,
        host: &str,
        path: &str,
    ) -> oneshot::Receiver<Result<u64, String>> {
        let (tx, rx) = oneshot::channel();
        let proxy = self.proxy.clone();
        let (host, path) = (host.to_owned(), path.to_owned());
        self.rt.spawn(async move {
            let r = proxy
                .delete(wire(side), &host, &path)
                .await
                .map_err(crate::bus::describe);
            let _ = tx.send(r);
        });
        rx
    }

    /// Remove one directory, which has to be empty already.
    pub fn remove_dir(
        &self,
        side: Side,
        host: &str,
        path: &str,
    ) -> oneshot::Receiver<Result<u64, String>> {
        let (tx, rx) = oneshot::channel();
        let proxy = self.proxy.clone();
        let (host, path) = (host.to_owned(), path.to_owned());
        self.rt.spawn(async move {
            let r = proxy
                .remove_dir(wire(side), &host, &path)
                .await
                .map_err(crate::bus::describe);
            let _ = tx.send(r);
        });
        rx
    }

    /// Rename `from` to `to`. Refused if `to` is taken — that refusal is the
    /// point, and it comes from the daemon so both sides make it the same way.
    pub fn rename(
        &self,
        side: Side,
        host: &str,
        from: &str,
        to: &str,
    ) -> oneshot::Receiver<Result<u64, String>> {
        let (tx, rx) = oneshot::channel();
        let proxy = self.proxy.clone();
        let (host, from, to) = (host.to_owned(), from.to_owned(), to.to_owned());
        self.rt.spawn(async move {
            let r = proxy
                .rename(wire(side), &host, &from, &to)
                .await
                .map_err(crate::bus::describe);
            let _ = tx.send(r);
        });
        rx
    }

    /// Make one directory.
    pub fn make_dir(
        &self,
        side: Side,
        host: &str,
        path: &str,
    ) -> oneshot::Receiver<Result<u64, String>> {
        let (tx, rx) = oneshot::channel();
        let proxy = self.proxy.clone();
        let (host, path) = (host.to_owned(), path.to_owned());
        self.rt.spawn(async move {
            let r = proxy
                .make_dir(wire(side), &host, &path)
                .await
                .map_err(crate::bus::describe);
            let _ = tx.send(r);
        });
        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_side_crosses_the_bus_as_the_words_the_daemon_matches_on() {
        // The daemon refuses anything else, and the refusal would read as a bug
        // in the daemon rather than as a typo here.
        assert_eq!(wire(Side::Local), "local");
        assert_eq!(wire(Side::Remote), "remote");
    }

    #[test]
    fn the_proxy_names_the_same_service_the_daemon_claims() {
        // Attribute macros cannot read consts, so the strings above are
        // literals. This is what holds them to the daemon's own names.
        assert_eq!(owlery_daemon::BUS_NAME, "io.owlery.Daemon");
        assert_eq!(owlery_daemon::OBJECT_PATH, "/io/owlery/Daemon");
    }
}
