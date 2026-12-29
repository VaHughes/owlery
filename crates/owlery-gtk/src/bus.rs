// SPDX-License-Identifier: GPL-3.0-or-later

//! One session-bus connection for the whole window.
//!
//! There were four, plus a fresh one for every credential reply, cancel and
//! forget. A D-Bus connection is a socket, an authentication handshake and a
//! reader task; opening one to send a single message is expensive, and the
//! reconnect-per-reply was the piece most likely to drift — a failed
//! `provide_secret` on a connection nobody kept was silently dropped, leaving
//! `ssh` to wait out the daemon's three-minute timeout.
//!
//! Shared rather than passed around: every user of it is already inside a
//! `tokio` task on the same runtime, and threading a connection through four
//! clients and a dialog would be ceremony for something the process has exactly
//! one of.

use std::future::Future;
use std::sync::Arc;

use futures::{FutureExt, Stream, StreamExt};
use tokio::sync::{watch, OnceCell};

static SESSION: OnceCell<zbus::Connection> = OnceCell::const_new();

/// The session bus, opened once.
///
/// A failure is not cached: a daemon that starts later, or a bus that was not
/// ready at launch, should be reachable on the next attempt rather than for the
/// life of the process.
///
/// In a Flatpak this also starts the daemon when nothing owns its name, which
/// D-Bus activation does everywhere else (`owlery_daemon::sandbox`). Asked on
/// every call rather than once, so a daemon that has since crashed is started
/// again by the next thing the window does, as activation would. A failure is
/// logged and the connection still returned: the caller's own call then fails
/// with the error the window already knows how to explain.
pub async fn session() -> Result<zbus::Connection, zbus::Error> {
    let conn = SESSION
        .get_or_try_init(|| async {
            let conn = zbus::Connection::session().await?;
            owlery_daemon::caller::register_window(&conn).await?;
            Ok::<_, zbus::Error>(conn)
        })
        .await
        .cloned()?;
    if let Err(e) = owlery_daemon::sandbox::ensure_running(&conn).await {
        tracing::warn!("{e}");
    }
    Ok(conn)
}

/// Queue and editor signals invalidate a complete listing. A slow or
/// background tab needs the latest snapshot, never a backlog of old ones.
/// An Arc lets GTK release the watch lock before touching a widget.
pub(crate) type Listings<T> = watch::Receiver<Result<Arc<[T]>, String>>;

pub(crate) fn watch_list<T, S, F, R>(first: Vec<T>, mut changes: S, mut list: F) -> Listings<T>
where
    T: Send + Sync + 'static,
    S: Stream + Unpin + Send + 'static,
    F: FnMut() -> R + Send + 'static,
    R: Future<Output = zbus::Result<Vec<T>>> + Send,
{
    let (tx, rx) = watch::channel(Ok(first.into()));
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tx.closed() => return,
                signal = changes.next() => if signal.is_none() { return },
            }
            // A burst of notifications already waiting needs one read. Cap
            // the drain so a busy daemon can never starve the listing.
            for _ in 0..64 {
                if !matches!(changes.next().now_or_never(), Some(Some(_))) {
                    break;
                }
            }
            let result = tokio::select! {
                _ = tx.closed() => return,
                reply = list() => reply,
            };
            if tx.send(result.map(Arc::from).map_err(describe)).is_err() {
                return;
            }
        }
    });
    rx
}

/// The daemon supplies plain, operation-specific reasons. The bus error
/// name is useful for diagnosis, but never tells a user how to recover.
pub(crate) fn describe(error: zbus::Error) -> String {
    use zbus::fdo::Error::*;
    tracing::warn!(%error, "transfer service request failed");
    // zbus promotes standard D-Bus error replies (including Failed) to FDO.
    // Only a custom domain's replies arrive as MethodError.
    match error {
        zbus::Error::FDO(e) => match *e {
            ServiceUnknown(_) | NameHasNoOwner(_) =>
                "The transfer daemon is not running. Reopen Owlery to reconnect.".into(),
            UnknownMethod(_) | UnknownInterface(_) =>
                "This version of the daemon does not support that action. Update and restart both Owlery and its daemon.".into(),
            NoReply(_) | Timeout(_) | TimedOut(_) =>
                "The transfer daemon did not reply. Check Transfers and History before trying again.".into(),
            Failed(reason) | InvalidArgs(reason) | AccessDenied(reason) if !reason.trim().is_empty() => reason,
            _ => "The daemon could not complete the request. Check Transfers and try again.".into(),
        },
        zbus::Error::MethodError(_, Some(reason), _) if !reason.trim().is_empty() => reason,
        _ => "Lost contact with the transfer daemon. Reopen Owlery and check Transfers before trying again.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bus_failure_keeps_the_reason_and_leaves_the_protocol_in_the_log() {
        let reason = "Could not remove this folder. Check its permissions.";
        use zbus::fdo::Error;
        assert_eq!(describe(Error::Failed(reason.into()).into()), reason);
        let message = describe(Error::ServiceUnknown("Name not activatable".into()).into());
        assert!(message.contains("Reopen Owlery") && !message.contains("activatable"));
        assert!(describe(Error::NoReply(String::new()).into()).contains("History"));
        assert!(describe(Error::UnknownMethod(String::new()).into()).contains("Update"));
    }
}

#[cfg(test)]
mod listing_tests {
    use super::*;
    use futures::channel::mpsc;

    #[tokio::test]
    async fn slow_views_get_the_latest_list_and_closing_releases_an_idle_subscription() {
        let (notify, changes) = mpsc::unbounded();
        let mut revision = 0;
        let mut rx = watch_list(vec![0], changes, move || {
            revision += 1;
            std::future::ready(Ok(vec![revision]))
        });
        assert_eq!(&**rx.borrow_and_update().as_ref().unwrap(), &[0]);
        for _ in 0..16 {
            notify.unbounded_send(()).unwrap();
        }
        rx.changed().await.unwrap();
        assert_eq!(&**rx.borrow_and_update().as_ref().unwrap(), &[1]);
        notify.unbounded_send(()).unwrap();
        tokio::task::yield_now().await;
        notify.unbounded_send(()).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(&**rx.borrow_and_update().as_ref().unwrap(), &[3]);
        drop(rx);
        tokio::task::yield_now().await;
        assert!(notify.is_closed());
    }
}
