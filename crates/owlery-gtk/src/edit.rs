// SPDX-License-Identifier: GPL-3.0-or-later

//! Talking to the daemon about files open in an editor.
//!
//! The client half of `io.owlery.Edit1`, shaped exactly like [`crate::queue`]'s
//! and for the same reasons: typed proxy so a signature drift fails at
//! deserialize time rather than quietly returning nothing, and a channel
//! carrying a whole listing per change rather than a delta, because a client
//! that rebuilds from scratch cannot drift out of step with the daemon.
//!
//! Launching the editor is here too, and it is the one part of this feature
//! that genuinely belongs to a process with a display. Everything else — the
//! fetch, the watch, the save back, and the refusal to overwrite a copy that
//! moved underneath — is the daemon's, which is what makes closing the window
//! mid-edit harmless in the same way closing it mid-transfer is
//! (`owlery_daemon::edit` has the argument).

use owlery_daemon::service::EditView;

use tokio::runtime::Handle;

use crate::edit_view::Launch;

/// Client-side view of `io.owlery.Edit1`.
#[zbus::proxy(
    interface = "io.owlery.Edit1",
    default_service = "io.owlery.Daemon",
    default_path = "/io/owlery/Daemon"
)]
trait Edit {
    fn begin(&self, host: &str, remote: &str) -> zbus::Result<(u64, String)>;
    fn reload(&self, id: u64) -> zbus::Result<(u64, String)>;
    fn end(&self, id: u64) -> zbus::Result<String>;
    fn list(&self) -> zbus::Result<Vec<EditView>>;

    #[zbus(signal)]
    fn edits_changed(&self) -> zbus::Result<()>;
}

/// A connected daemon, callable from the GTK thread.
#[derive(Clone)]
pub struct EditClient {
    rt: Handle,
    proxy: EditProxy<'static>,
}

/// Latest snapshot of the open edit sessions.
pub type Updates = crate::bus::Listings<EditView>;

impl EditClient {
    /// Connect, take a first listing, and start watching.
    pub fn connect(
        rt: Handle,
    ) -> tokio::sync::oneshot::Receiver<Result<(EditClient, Updates), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = rt.clone();
        rt.spawn(async move {
            let _ = tx.send(Self::establish(handle).await);
        });
        rx
    }

    async fn establish(rt: Handle) -> Result<(EditClient, Updates), String> {
        let conn = crate::bus::session().await.map_err(crate::bus::describe)?;
        let proxy = EditProxy::new(&conn).await.map_err(crate::bus::describe)?;

        // Subscribed before the first listing, for the same reason the queue
        // client is: a change landing between the two would be missed, and a
        // session that reached `ready` in that gap would never get its editor
        // opened.
        let stream = proxy
            .receive_edits_changed()
            .await
            .map_err(crate::bus::describe)?;
        let first = proxy.list().await.map_err(crate::bus::describe)?;

        let watcher = proxy.clone();
        let rx = crate::bus::watch_list(first, stream, move || {
            let watcher = watcher.clone();
            async move { watcher.list().await }
        });

        Ok((EditClient { rt, proxy }, rx))
    }

    /// Start editing `remote` on `host`.
    ///
    /// Answers the session and the path to open — **before the file is there**.
    /// The caller waits for the session to reach `ready` on the updates channel
    /// and launches the editor then; an editor pointed at a file mid-download
    /// fires its own "the file changed on disk" prompt within the second.
    pub fn begin(
        &self,
        host: &str,
        remote: &str,
    ) -> tokio::sync::oneshot::Receiver<Result<(u64, String), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let proxy = self.proxy.clone();
        let (host, remote) = (host.to_owned(), remote.to_owned());
        self.rt.spawn(async move {
            let r = proxy
                .begin(&host, &remote)
                .await
                .map_err(crate::bus::describe);
            let _ = tx.send(r);
        });
        rx
    }

    /// Read after registering a launch request. A fast download can announce
    /// `ready` before the method reply arrives, so signals alone are insufficient.
    pub fn list(&self) -> tokio::sync::oneshot::Receiver<Result<Vec<EditView>, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let proxy = self.proxy.clone();
        self.rt.spawn(async move {
            let _ = tx.send(proxy.list().await.map_err(crate::bus::describe));
        });
        rx
    }

    /// Open the server's version while preserving the previous working copy.
    pub fn reload(&self, id: u64) -> tokio::sync::oneshot::Receiver<Result<(u64, String), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let proxy = self.proxy.clone();
        self.rt.spawn(async move {
            let result = proxy.reload(id).await.map_err(crate::bus::describe);
            let _ = tx.send(result);
        });
        rx
    }

    /// Stop editing. Answers where the working copy was left, or an empty
    /// string when the daemon removed it because the server had every change.
    pub fn end(&self, id: u64) -> tokio::sync::oneshot::Receiver<Result<String, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let proxy = self.proxy.clone();
        self.rt.spawn(async move {
            let r = proxy.end(id).await.map_err(crate::bus::describe);
            let _ = tx.send(r);
        });
        rx
    }
}

/// Open `path` in the user's editor.
///
/// What to run is decided by [`crate::edit_view::launch`]; this runs it. Two
/// deliberate choices about the running:
///
/// * **Not waited on.** Most editors fork and return immediately, and the ones
///   that do not are being watched by the daemon anyway — which is the point of
///   the daemon owning the watch. A window that waited would be a window that
///   had stopped drawing.
/// * **A failure is reported, not swallowed.** The commonest cause is a typo in
///   the editor setting, and the failure mode without this is "I pressed Ctrl+E
///   and nothing happened" for a feature that is otherwise working perfectly.
///
/// # Errors
/// The sentence to put in the status line.
pub fn open_in_editor(path: &std::path::Path, setting: &str) -> Result<(), String> {
    match crate::edit_view::launch(setting, path) {
        Launch::Desktop => {
            use gtk4::prelude::FileExt as _;
            let file = gtk4::gio::File::for_path(path);
            gtk4::gio::AppInfo::launch_default_for_uri(
                &file.uri(),
                gtk4::gio::AppLaunchContext::NONE,
            )
            .map_err(|e| {
                format!(
                    "nothing on this desktop is set up to open {}: {e}. \
                     Name an editor in Settings.",
                    path.display()
                )
            })
        }
        Launch::Command(argv) => {
            let (program, args) = argv
                .split_first()
                .expect("launch never yields an empty argv");
            let child = std::process::Command::new(program)
                .args(args)
                // Detached from our streams: an editor inheriting the window's
                // stdout writes into whatever terminal Owlery was started from,
                // which for a desktop launch is nowhere and for a terminal
                // launch is on top of our own logging.
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("could not run “{program}”: {e}"))?;
            // Reaped on a thread of its own. Most editor commands are launchers
            // that fork and exit immediately, and a `Child` nobody waits on is a
            // zombie for the life of the window — one per Ctrl+E. A thread
            // rather than a periodic sweep because the wait *is* the whole job:
            // it blocks in `waitpid` and costs a stack, and for the editors that
            // do stay in the foreground (`code --wait`) it lives exactly as long
            // as the file is open, which is the right lifetime.
            std::thread::spawn(move || {
                let mut child = child;
                let _ = child.wait();
            });
            Ok(())
        }
    }
}
